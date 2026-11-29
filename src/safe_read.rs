//! Opt-in incremental reads. Strategies describe command semantics; the runner
//! owns probing, cancellation, and streaming without retaining the full reply.
use std::sync::atomic::{AtomicBool, Ordering};

use redis::{RedisResult, Value};
use serde::Deserialize;

use crate::session::Session;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Settings {
    pub threshold: u64,
    pub batch_size: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            threshold: 10_000,
            batch_size: 128,
        }
    }
}

impl Settings {
    pub fn validate(self) -> Result<(), String> {
        if self.batch_size == 0 || self.batch_size > i64::MAX as u64 {
            return Err("safe-reads.batch-size must be between 1 and 9223372036854775807".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Projection {
    Items,
    Pairs,
    Fields,
    Values,
}

#[derive(Clone, Copy, Debug)]
enum Strategy {
    Keys,
    Collection {
        probe: &'static str,
        scan: &'static str,
        projection: Projection,
    },
    Rank {
        probe: &'static str,
        list: bool,
    },
}

// Adding a cursor-based collection read needs only a descriptor and tests.
// Ordered reads use rank paging: ZSCAN would change ZRANGE's ordering.
const STRATEGIES: &[(&[u8], Strategy)] = &[
    (b"KEYS", Strategy::Keys),
    (
        b"SMEMBERS",
        Strategy::Collection {
            probe: "SCARD",
            scan: "SSCAN",
            projection: Projection::Items,
        },
    ),
    (
        b"HGETALL",
        Strategy::Collection {
            probe: "HLEN",
            scan: "HSCAN",
            projection: Projection::Pairs,
        },
    ),
    (
        b"HKEYS",
        Strategy::Collection {
            probe: "HLEN",
            scan: "HSCAN",
            projection: Projection::Fields,
        },
    ),
    (
        b"HVALS",
        Strategy::Collection {
            probe: "HLEN",
            scan: "HSCAN",
            projection: Projection::Values,
        },
    ),
    (
        b"LRANGE",
        Strategy::Rank {
            probe: "LLEN",
            list: true,
        },
    ),
    (
        b"ZRANGE",
        Strategy::Rank {
            probe: "ZCARD",
            list: false,
        },
    ),
    (
        b"ZREVRANGE",
        Strategy::Rank {
            probe: "ZCARD",
            list: false,
        },
    ),
];

#[derive(Debug)]
pub struct Request {
    pub args: Vec<Vec<u8>>,
    settings: Settings,
    strategy: Strategy,
    bounds: Option<(i64, i64)>,
    scores: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Direct,
    Cursor,
    Pages { start: i64, stop: i64 },
}

fn index(bytes: &[u8]) -> Option<i64> {
    // Match Redis's canonical integer syntax; never turn invalid input into
    // a successful replacement command (e.g. +1, 01, or whitespace).
    let text = std::str::from_utf8(bytes).ok()?;
    let value: i64 = text.parse().ok()?;
    (value.to_string() == text).then_some(value)
}

impl Request {
    pub fn new(
        args: &[Vec<u8>],
        settings: Settings,
    ) -> Result<Option<Self>, String> {
        settings.validate()?;
        let Some((_, &strategy)) = args.first().and_then(|command| {
            STRATEGIES
                .iter()
                .find(|(name, _)| command.eq_ignore_ascii_case(name))
                .map(|(name, strategy)| (name, strategy))
        }) else {
            return Ok(None);
        };
        let mut bounds = None;
        let mut scores = false;
        match strategy {
            Strategy::Keys | Strategy::Collection { .. } => {
                if args.len() != 2 {
                    return Err(format!(
                        "Usage: {} <{}>",
                        String::from_utf8_lossy(&args[0]),
                        if matches!(strategy, Strategy::Keys) {
                            "pattern"
                        } else {
                            "key"
                        }
                    ));
                }
            }
            Strategy::Rank { list, .. } => {
                // Leave unsupported forms to the server. In particular,
                // BYSCORE/BYLEX/LIMIT must not be interpreted as rank bounds.
                if args.len() < 4 || (list && args.len() != 4) {
                    return Ok(None);
                }
                let (Some(start), Some(stop)) =
                    (index(&args[2]), index(&args[3]))
                else {
                    return Ok(None);
                };
                let mut reverse = false;
                for option in &args[4..] {
                    if option.eq_ignore_ascii_case(b"WITHSCORES") && !scores {
                        scores = true;
                    } else if option.eq_ignore_ascii_case(b"REV")
                        && args[0].eq_ignore_ascii_case(b"ZRANGE")
                        && !reverse
                    {
                        reverse = true;
                    } else {
                        return Ok(None);
                    }
                }
                bounds = Some((start, stop));
            }
        }
        Ok(Some(Self {
            args: args.to_vec(),
            settings,
            strategy,
            bounds,
            scores,
        }))
    }

    /// A small range near an end is cheap without knowing the collection's
    /// size. Opposite-sign bounds need a length; deep list offsets do too.
    fn bounded_direct(&self) -> bool {
        let Some((start, stop)) = self.bounds else {
            return false;
        };
        if (start < 0) != (stop < 0) {
            return false;
        }
        let count =
            u64::try_from(stop.saturating_sub(start).saturating_add(1).max(0))
                .unwrap_or(u64::MAX);
        if count == 0 {
            return true;
        }
        let traversal =
            if matches!(self.strategy, Strategy::Rank { list: true, .. }) {
                if start < 0 {
                    start.unsigned_abs().saturating_sub(1)
                } else {
                    start.unsigned_abs()
                }
            } else {
                0
            };
        count.saturating_add(traversal) <= self.settings.threshold
    }

    fn probe(&self) -> Option<Vec<Vec<u8>>> {
        if self.bounded_direct() {
            return None;
        }
        let probe = match self.strategy {
            Strategy::Keys => return None,
            Strategy::Collection { probe, .. }
            | Strategy::Rank { probe, .. } => probe,
        };
        Some(vec![probe.as_bytes().to_vec(), self.args[1].clone()])
    }

    fn plan(&self, length: Option<i64>) -> Plan {
        if matches!(self.strategy, Strategy::Keys) {
            return Plan::Cursor;
        }
        let Some(length) = length else {
            // Only bounded_direct permits skipping a probe.
            return Plan::Direct;
        };
        if let Some((start, stop)) = self.bounds {
            let count = crate::estimate::range_count(length, start, stop);
            if count <= self.settings.threshold {
                return Plan::Direct;
            }
            let start = if start < 0 {
                length.saturating_add(start)
            } else {
                start
            }
            .max(0);
            return Plan::Pages {
                start,
                stop: start.saturating_add(
                    i64::try_from(count).unwrap_or(i64::MAX) - 1,
                ),
            };
        }
        if length.unsigned_abs() <= self.settings.threshold {
            Plan::Direct
        } else {
            Plan::Cursor
        }
    }

    fn cursor_args(&self, cursor: u64) -> Vec<Vec<u8>> {
        let mut args = match self.strategy {
            Strategy::Keys => vec![
                b"SCAN".to_vec(),
                cursor.to_string().into_bytes(),
                b"MATCH".to_vec(),
                self.args[1].clone(),
            ],
            Strategy::Collection { scan, .. } => vec![
                scan.as_bytes().to_vec(),
                self.args[1].clone(),
                cursor.to_string().into_bytes(),
            ],
            Strategy::Rank { .. } => unreachable!(),
        };
        args.extend([
            b"COUNT".to_vec(),
            self.settings.batch_size.to_string().into_bytes(),
        ]);
        args
    }

    fn page_args(&self, start: i64, stop: i64) -> Vec<Vec<u8>> {
        let mut args = self.args.clone();
        args[2] = start.to_string().into_bytes();
        args[3] = stop.to_string().into_bytes();
        args
    }

    fn warn_traversal(&self, length: Option<i64>, plan: &Plan) -> bool {
        if !matches!(self.strategy, Strategy::Rank { list: true, .. }) {
            return false;
        }
        let (Some(length), Some((start, stop))) = (length, self.bounds) else {
            return false;
        };
        let normalized = if start < 0 {
            length.saturating_add(start)
        } else {
            start
        }
        .clamp(0, length);
        let traversal = normalized.min(length.saturating_sub(normalized));
        !matches!(plan, Plan::Direct)
            || (crate::estimate::range_count(length, start, stop) > 0
                && traversal.unsigned_abs() > self.settings.threshold)
    }

    const fn projection(&self) -> Projection {
        match self.strategy {
            Strategy::Collection { projection, .. } => projection,
            Strategy::Rank { .. } if self.scores => Projection::Pairs,
            _ => Projection::Items,
        }
    }
}

fn invalid_reply() -> redis::RedisError {
    (redis::ErrorKind::Client, "Invalid safe-read reply").into()
}

/// Keep hash field/value and sorted-set member/score associations together.
/// RESP2 represents pairs flat; RESP3 sorted-set replies nest each pair.
fn project(reply: Value, projection: Projection) -> RedisResult<Vec<Value>> {
    let Value::Array(items) = reply else {
        return Err(invalid_reply());
    };
    if matches!(projection, Projection::Items) {
        return Ok(items);
    }
    let project_pair = |first: Value, second: Value| match projection {
        Projection::Pairs => Value::Array(vec![first, second]),
        Projection::Fields => first,
        Projection::Values => second,
        Projection::Items => unreachable!(),
    };
    if items.first().is_some_and(|v| matches!(v, Value::Array(_))) {
        return items
            .into_iter()
            .map(|value| match value {
                Value::Array(pair) => {
                    let Ok([first, second]): Result<[Value; 2], _> =
                        pair.try_into()
                    else {
                        return Err(invalid_reply());
                    };
                    Ok(project_pair(first, second))
                }
                _ => Err(invalid_reply()),
            })
            .collect();
    }
    if items.len() % 2 != 0 {
        return Err(invalid_reply());
    }
    let mut result = Vec::with_capacity(items.len() / 2);
    let mut items = items.into_iter();
    while let Some(first) = items.next() {
        let second = items.next().ok_or_else(invalid_reply)?;
        result.push(project_pair(first, second));
    }
    Ok(result)
}

/// The worker calls this on its execution connection, never on the terminal
/// thread or inside MULTI/WATCH. Failed probes do not fall back to a huge read.
pub async fn run(
    session: &mut Session,
    request: &Request,
    cancelled: &AtomicBool,
    mut push: impl FnMut(&Value),
    mut publish: impl FnMut(Vec<Value>) -> bool,
    mut notice: impl FnMut(&str),
) -> RedisResult<()> {
    if !session.assistance_allowed() {
        return Err((
            redis::ErrorKind::Client,
            "Safe reads are unavailable during MULTI, WATCH, or streaming",
        )
            .into());
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let length = if let Some(probe) = request.probe() {
        let reply = session.execute_with_push(&probe, &mut push).await?;
        let length: i64 = redis::from_redis_value(reply)?;
        if length < 0 {
            return Err(invalid_reply());
        }
        Some(length)
    } else {
        None
    };
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let plan = request.plan(length);
    if request.warn_traversal(length, &plan) {
        notice(
            "LRANGE has no scan cursor: paging limits replies, but offset traversal can still block Redis and increase total work.",
        );
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    match plan {
        Plan::Direct => {
            let reply =
                session.execute_with_push(&request.args, &mut push).await?;
            if !cancelled.load(Ordering::Relaxed) {
                publish(vec![reply]);
            }
        }
        Plan::Cursor => {
            let mut cursor = 0;
            loop {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let address = session.config.info.addr().clone();
                let reply = session
                    .execute_with_push(&request.cursor_args(cursor), &mut push)
                    .await?;
                if cursor != 0 && address != *session.config.info.addr() {
                    return Err((
                        redis::ErrorKind::Client,
                        "Server changed during scan; restart the safe read",
                    )
                        .into());
                }
                let (next, items): (u64, Value) =
                    redis::from_redis_value(reply)?;
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                if !publish(project(items, request.projection())?) || next == 0
                {
                    break;
                }
                cursor = next;
            }
        }
        Plan::Pages { mut start, stop } => {
            let batch = i64::try_from(request.settings.batch_size)
                .map_err(|_| invalid_reply())?;
            while start <= stop && !cancelled.load(Ordering::Relaxed) {
                let end = start.saturating_add(batch - 1).min(stop);
                let reply = session
                    .execute_with_push(
                        &request.page_args(start, end),
                        &mut push,
                    )
                    .await?;
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let items = project(reply, request.projection())?;
                // A deletion/shrink cannot extend the initial range forever.
                let short =
                    (items.len() as u64) < (end - start + 1).unsigned_abs();
                if !publish(items) || short || end == stop {
                    break;
                }
                start = end + 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(line: &str, threshold: u64) -> Request {
        let args = crate::input::parse(line)
            .words
            .into_iter()
            .map(|word| word.bytes)
            .collect::<Vec<_>>();
        Request::new(
            &args,
            Settings {
                threshold,
                batch_size: 3,
            },
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn cursor_descriptors_preserve_binary_keys_patterns_and_case() {
        for (line, probe, scan) in [
            (r#"sMeMbErS "a b\x00\xff*""#, "SCARD", "SSCAN"),
            (r#"HGETALL "a b\x00\xff*""#, "HLEN", "HSCAN"),
            (r#"HKEYS "a b\x00\xff*""#, "HLEN", "HSCAN"),
            (r#"HVALS "a b\x00\xff*""#, "HLEN", "HSCAN"),
        ] {
            let request = request(line, 5);
            assert_eq!(request.args[1], b"a b\0\xff*");
            assert_eq!(request.probe().unwrap()[0], probe.as_bytes());
            assert_eq!(request.plan(Some(5)), Plan::Direct);
            assert_eq!(request.plan(Some(6)), Plan::Cursor);
            assert_eq!(
                request.cursor_args(42),
                [
                    scan.as_bytes().to_vec(),
                    b"a b\0\xff*".to_vec(),
                    b"42".to_vec(),
                    b"COUNT".to_vec(),
                    b"3".to_vec(),
                ]
            );
        }
        let keys = request(r#"KEYS "a[bc]\x00\xff*""#, u64::MAX);
        assert!(keys.probe().is_none());
        assert_eq!(keys.plan(None), Plan::Cursor);
        assert_eq!(keys.cursor_args(9)[3], b"a[bc]\0\xff*");
        assert_eq!(request("SMEMBERS s", 0).plan(Some(0)), Plan::Direct);
        assert_eq!(request("SMEMBERS s", 0).plan(Some(1)), Plan::Cursor);
    }

    #[test]
    fn small_ranges_skip_probes_but_mixed_bounds_and_deep_lists_do_not() {
        for line in [
            "LRANGE l 0 4",
            "LRANGE l -5 -1",
            "ZRANGE z 500000000 500000004",
            "ZREVRANGE z -5 -1 WITHSCORES",
            "LRANGE l 500000000 1",
        ] {
            let request = request(line, 10);
            assert!(request.probe().is_none(), "{line}");
            assert_eq!(request.plan(None), Plan::Direct);
        }
        for line in ["LRANGE l 0 -1", "LRANGE l -5 9", "LRANGE l 0 10"] {
            assert!(request(line, 10).probe().is_some());
        }
        let deep = request("LRANGE l 500000000 500000004", 10);
        assert!(deep.probe().is_some());
        assert_eq!(deep.plan(Some(1_000_000_000)), Plan::Direct);
        assert!(deep.warn_traversal(Some(1_000_000_000), &Plan::Direct));
        assert!(!deep.warn_traversal(Some(5), &Plan::Direct));
        let all = request("LRANGE l 0 -1", 10);
        assert_eq!(all.plan(Some(10)), Plan::Direct);
        assert_eq!(all.plan(Some(11)), Plan::Pages { start: 0, stop: 10 });
    }

    #[test]
    fn normalized_ranges_handle_negative_empty_and_extreme_bounds() {
        for (length, start, stop, expected) in [
            (
                20,
                -6,
                -1,
                Plan::Pages {
                    start: 14,
                    stop: 19,
                },
            ),
            (20, -100, 100, Plan::Pages { start: 0, stop: 19 }),
            (20, 19, 10, Plan::Direct),
            (20, 30, 40, Plan::Direct),
            (20, 0, -30, Plan::Direct),
            (0, 0, -1, Plan::Direct),
            (20, i64::MIN, i64::MAX, Plan::Pages { start: 0, stop: 19 }),
            (
                i64::MAX,
                0,
                -1,
                Plan::Pages {
                    start: 0,
                    stop: i64::MAX - 1,
                },
            ),
        ] {
            let request = request(&format!("LRANGE l {start} {stop}"), 5);
            assert_eq!(request.plan(Some(length)), expected);
        }
        // Compare normalized plans with literal slice-index selection over
        // many short lists, including ranges crossing either end.
        for length in 0_i64..12 {
            for start in -15_i64..15 {
                for stop in -15_i64..15 {
                    let request =
                        request(&format!("LRANGE l {start} {stop}"), 2);
                    let first = if start < 0 { length + start } else { start };
                    let last = if stop < 0 { length + stop } else { stop };
                    let selected = (0..length)
                        .filter(|&i| i >= first.max(0) && i <= last)
                        .collect::<Vec<_>>();
                    match request.plan(Some(length)) {
                        Plan::Pages { start, stop } => {
                            assert_eq!(
                                (start..=stop).collect::<Vec<_>>(),
                                selected
                            );
                            assert!(selected.len() > 2);
                        }
                        Plan::Direct => assert!(selected.len() <= 2),
                        Plan::Cursor => panic!("lists have no scan cursor"),
                    }
                }
            }
        }
    }

    #[test]
    fn sorted_set_paging_preserves_options_and_rejects_other_range_forms() {
        let request = request("zrange z -10 -1 rev withscores", 3);
        assert_eq!(
            request.plan(Some(20)),
            Plan::Pages {
                start: 10,
                stop: 19
            }
        );
        let args = request.page_args(10, 12);
        assert_eq!(
            args,
            ["zrange", "z", "10", "12", "rev", "withscores"]
                .map(|s| s.as_bytes().to_vec())
        );
        for line in [
            "ZRANGE z 0 10 BYSCORE",
            "ZRANGE z - + BYLEX",
            "ZRANGE z 0 5 LIMIT 0 2",
            "ZRANGE z 0 1 REV REV",
            "ZRANGE z 0 1 WITHSCORES WITHSCORES",
            "ZREVRANGE z 0 5 REV",
            "LRANGE l +1 2",
            "LRANGE l 01 2",
            "LRANGE l -0 2",
            "LRANGE l 0 1 extra",
            "LRANGE l 9223372036854775808 -1",
            "GET k",
            "SUNION a b",
        ] {
            let args = crate::input::parse(line)
                .words
                .into_iter()
                .map(|word| word.bytes)
                .collect::<Vec<_>>();
            assert!(
                Request::new(&args, Settings::default()).unwrap().is_none(),
                "{line}"
            );
        }
    }

    #[test]
    fn projection_preserves_pairs_binary_data_duplicates_and_empty_batches() {
        let field = Value::BulkString(b"f\0\xff".to_vec());
        let value = Value::BulkString(Vec::new());
        let flat = Value::Array(vec![
            field.clone(),
            value.clone(),
            field.clone(),
            value.clone(),
        ]);
        assert_eq!(
            project(flat.clone(), Projection::Fields).unwrap(),
            [field.clone(), field.clone()]
        );
        assert_eq!(
            project(flat.clone(), Projection::Values).unwrap(),
            [value.clone(), value.clone()]
        );
        let pairs = vec![Value::Array(vec![field, value]); 2];
        assert_eq!(project(flat, Projection::Pairs).unwrap(), pairs);
        assert_eq!(
            project(Value::Array(pairs.clone()), Projection::Pairs).unwrap(),
            pairs
        );
        for projection in [
            Projection::Items,
            Projection::Pairs,
            Projection::Fields,
            Projection::Values,
        ] {
            assert_eq!(
                project(Value::Array(vec![]), projection).unwrap(),
                Vec::<Value>::new()
            );
        }
        assert!(
            project(Value::Array(vec![Value::Int(1)]), Projection::Pairs)
                .is_err()
        );
        assert!(project(Value::Nil, Projection::Items).is_err());
    }

    #[test]
    fn configuration_and_arity_are_validated() {
        for source in [
            "[safe-reads]\nbatch-size = 0",
            "[safe-reads]\nbatch-size = -1",
            "[safe-reads]\nthreshold = -1",
            "[safe-reads]\nunknown = 1",
        ] {
            assert!(crate::config::Settings::parse(source).is_err());
        }
        for line in ["KEYS", "KEYS a b", "SMEMBERS", "HGETALL a b"] {
            let args = line
                .split_whitespace()
                .map(|s| s.as_bytes().to_vec())
                .collect::<Vec<_>>();
            assert!(Request::new(&args, Settings::default()).is_err());
        }
        assert!(
            Settings {
                threshold: 0,
                batch_size: u64::MAX
            }
            .validate()
            .is_err()
        );
    }
}
