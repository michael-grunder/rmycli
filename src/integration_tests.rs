//! Each test owns an isolated Redis process, socket, and temporary directory.
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use redis::{Connection, ConnectionAddr, IntoConnectionInfo, Value};

use crate::{
    estimate, input,
    metadata::Catalog,
    scan::{self, Discovery, Limits},
    session::{Config, Session, command},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct RedisFixture {
    child: Child,
    path: PathBuf,
    config: Config,
}

impl RedisFixture {
    fn new() -> Self {
        Self::with_args(&[])
    }

    fn with_args(args: &[&str]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "rmycli-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        let socket = path.join("redis.sock");
        let log_path = path.join("redis.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let child = Command::new("redis-server")
            .args([
                "--port",
                "0",
                "--save",
                "",
                "--appendonly",
                "no",
                "--unixsocket",
            ])
            .arg(&socket)
            .args(["--unixsocketperm", "700", "--dir"])
            .arg(&path)
            .args(args)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("install redis-server to run isolated integration tests");
        let mut info = ("127.0.0.1", 6379).into_connection_info().unwrap();
        info = info.set_addr(ConnectionAddr::Unix(socket));
        let mut fixture = Self {
            child,
            path,
            config: Config {
                auth_store: None,
                binary_auth: false,
                info,
                tls: None,
                timeout: Duration::from_millis(300),
                connect_timeout: Some(Duration::from_millis(300)),
                name: None,
                cluster: crate::session::ClusterMode::Auto,
                output: crate::output::Options::default(),
                show_pushes: false,
            },
        };
        let start = Instant::now();
        while let Err(error) = fixture.config.connect_auxiliary() {
            let status = fixture.child.try_wait().unwrap();
            assert!(
                status.is_none() && start.elapsed() < Duration::from_secs(5),
                "isolated Redis failed to start (exit: {status:?}): {error}\n{}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        fixture
    }
    fn connection(&self) -> Connection {
        self.config.connect_auxiliary().unwrap()
    }
}
impl Drop for RedisFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn worker_command(
    workers: &crate::worker::Workers,
    command: &str,
) -> Vec<String> {
    workers
        .execution
        .send(crate::worker::Execution::Run(
            input::parse(command)
                .words
                .into_iter()
                .map(|word| word.bytes)
                .collect(),
        ))
        .unwrap();
    match workers.events.recv_timeout(Duration::from_secs(3)).unwrap() {
        crate::worker::Event::Executed { lines, .. } => lines,
        _ => panic!("expected command reply"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn config_completion_reads_matching_names_and_handles_denied_lookups() {
    use crate::worker::{Assistance, Event, Workers};

    let fixture = RedisFixture::new();
    let workers =
        Workers::start(Session::open(fixture.config.clone()).await.unwrap());
    assert!(matches!(
        workers.events.recv().unwrap(),
        Event::Connected { .. }
    ));
    let lookup = |pattern: &[u8]| {
        workers
            .assistance
            .send(Assistance::ConfigNames {
                generation: workers.current(),
                config: fixture.config.clone(),
                pattern: pattern.to_vec(),
            })
            .unwrap();
        let Event::Discovered { result, .. } =
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected configuration names")
        };
        result
    };
    let slowlog = lookup(b"slowlog-*").unwrap();
    assert!(slowlog.complete);
    assert!(slowlog.names.contains(b"slowlog-max-len".as_slice()));
    assert!(
        slowlog
            .names
            .contains(b"slowlog-log-slower-than".as_slice())
    );
    assert!(
        slowlog
            .names
            .iter()
            .all(|name| name.starts_with(b"slowlog-"))
    );
    assert_eq!(
        lookup(b"sl?wlog-max-le[n]").unwrap().names,
        [b"slowlog-max-len".to_vec()].into()
    );
    assert!(lookup(b"no-such-parameter-*").unwrap().names.is_empty());
    assert_eq!(
        worker_command(&workers, "ACL SETUSER default -config|get"),
        ["OK"]
    );
    assert!(lookup(b"slowlog-*").unwrap_err().contains("NOPERM"));
    assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn alternate_keys_scans_selected_database_and_empty_batches() {
    use crate::worker::{Event, Execution, Workers};
    use std::sync::{Arc, atomic::AtomicBool};

    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    redis::cmd("SET")
        .arg("wrong-db")
        .arg("x")
        .query::<()>(&mut connection)
        .unwrap();
    redis::cmd("SELECT")
        .arg(2)
        .query::<()>(&mut connection)
        .unwrap();
    let mut expected = Vec::new();
    let mut pipeline = redis::pipe();
    for n in 0..1000 {
        let key = format!("foo:{n}").into_bytes();
        expected.extend(
            fixture.config.output.lines(&Value::BulkString(key.clone())),
        );
        pipeline.cmd("SET").arg(key).arg("x").ignore();
    }
    let binary = b"foo:\0\xff\x1b";
    expected.extend(
        fixture
            .config
            .output
            .lines(&Value::BulkString(binary.to_vec())),
    );
    pipeline.cmd("SET").arg(binary.as_slice()).arg("x").ignore();
    pipeline.query::<()>(&mut connection).unwrap();
    expected.sort();

    let workers =
        Workers::start(Session::open(fixture.config.clone()).await.unwrap());
    assert!(matches!(
        workers.events.recv().unwrap(),
        Event::Connected { .. }
    ));
    worker_command(&workers, "SELECT 2");
    for pattern in [b"foo:*".as_slice(), b"missing:*", b"foo:\0\xff*"] {
        workers
            .execution
            .send(Execution::Safe {
                request: crate::safe_read::Request::new(
                    &[b"KEYS".to_vec(), pattern.to_vec()],
                    crate::safe_read::Settings::default(),
                )
                .unwrap()
                .unwrap(),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();
        let mut lines = Vec::new();
        let mut batches = 0;
        loop {
            match workers.events.recv_timeout(Duration::from_secs(3)).unwrap() {
                Event::Output(batch) => {
                    batches += 1;
                    lines.extend(batch);
                }
                Event::Executed {
                    lines,
                    connected,
                    allowed,
                    ..
                } => {
                    assert_eq!(lines, Vec::<String>::new());
                    assert!(connected && allowed);
                    break;
                }
                _ => panic!("unexpected scan event"),
            }
        }
        assert!(batches > 1);
        lines.sort();
        lines.dedup();
        match pattern {
            b"foo:*" => assert_eq!(lines, expected),
            b"missing:*" => assert_eq!(lines, Vec::<String>::new()),
            _ => assert_eq!(
                lines,
                fixture
                    .config
                    .output
                    .lines(&Value::BulkString(binary.to_vec()))
            ),
        }
    }
    assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn alternate_keys_cancellation_and_state_guards_preserve_connection() {
    use crate::worker::{Event, Execution, Workers};
    use std::sync::{Arc, atomic::AtomicBool};

    let fixture = RedisFixture::new();
    let mut pipeline = redis::pipe();
    for n in 0..20_000 {
        pipeline
            .cmd("SET")
            .arg(format!("key:{n}"))
            .arg("x")
            .ignore();
    }
    pipeline.query::<()>(&mut fixture.connection()).unwrap();
    let workers =
        Workers::start(Session::open(fixture.config.clone()).await.unwrap());
    let Event::Connected { client_id, .. } = workers.events.recv().unwrap()
    else {
        panic!("expected connection");
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    workers
        .execution
        .send(Execution::Safe {
            request: crate::safe_read::Request::new(
                &[b"KEYS".to_vec(), b"*".to_vec()],
                crate::safe_read::Settings::default(),
            )
            .unwrap()
            .unwrap(),
            cancelled: Arc::clone(&cancelled),
        })
        .unwrap();
    let mut keys = 0;
    loop {
        match workers.events.recv_timeout(Duration::from_secs(3)).unwrap() {
            Event::Output(lines) => {
                keys += lines.len();
                cancelled.store(true, Ordering::Relaxed);
            }
            Event::Executed {
                lines,
                client_id: after,
                connected,
                allowed,
                ..
            } => {
                assert_eq!(lines, Vec::<String>::new());
                assert!(connected && allowed);
                assert_eq!(after, client_id);
                break;
            }
            _ => panic!("unexpected scan event"),
        }
    }
    assert!(keys > 0 && keys < 20_000);
    assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
    assert_eq!(
        worker_command(&workers, "CLIENT ID"),
        [format!("(integer) {}", client_id.unwrap())]
    );

    for (start, stop) in [("MULTI", "DISCARD"), ("WATCH key:0", "UNWATCH")] {
        worker_command(&workers, start);
        workers
            .execution
            .send(Execution::Safe {
                request: crate::safe_read::Request::new(
                    &[b"KEYS".to_vec(), b"*".to_vec()],
                    crate::safe_read::Settings::default(),
                )
                .unwrap()
                .unwrap(),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();
        let Event::Executed {
            lines,
            connected,
            allowed,
            ..
        } = workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected scan rejection");
        };
        assert!(connected && !allowed);
        assert!(lines[0].contains("unavailable"));
        assert_eq!(worker_command(&workers, stop), ["OK"]);
    }
}

fn expected_safe_items(native: Value, line: &str) -> Vec<Value> {
    let mut expected = match native {
        Value::Array(items) | Value::Set(items) => items,
        Value::Map(pairs) => pairs
            .into_iter()
            .map(|(a, b)| Value::Array(vec![a, b]))
            .collect(),
        _ => panic!("unexpected native collection"),
    };
    if (line.starts_with("HGETALL") || line.contains("WITHSCORES"))
        && expected
            .first()
            .is_some_and(|v| !matches!(v, Value::Array(_)))
    {
        expected = expected
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| Value::Array(p.to_vec()))
            .collect();
    }
    expected
}

fn safe_read_fixture() -> RedisFixture {
    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    redis::cmd("SELECT")
        .arg(2)
        .query::<()>(&mut connection)
        .unwrap();
    let mut pipe = redis::pipe();
    for n in 0..21 {
        let member = format!("member:{n:02}\0").into_bytes();
        pipe.cmd("SADD")
            .arg(b"s\0\xff".as_slice())
            .arg(&member)
            .ignore();
        pipe.cmd("HSET")
            .arg("h")
            .arg(&member)
            .arg(b"same\0\xff".as_slice())
            .ignore();
        pipe.cmd("RPUSH").arg("l").arg(&member).ignore();
        pipe.cmd("ZADD").arg("z").arg(n).arg(&member).ignore();
    }
    pipe.query::<()>(&mut connection).unwrap();
    fixture
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn safe_collection_reads_and_ordered_pages_match_static_data() {
    use crate::safe_read::{Request, Settings};
    use std::sync::atomic::AtomicBool;

    let fixture = safe_read_fixture();
    for protocol in
        [redis::ProtocolVersion::RESP2, redis::ProtocolVersion::RESP3]
    {
        let mut config = fixture.config.clone();
        config.info = config.info.clone().set_redis_settings(
            config
                .info
                .redis_settings()
                .clone()
                .set_db(2)
                .set_protocol(protocol),
        );
        let mut session = Session::open(config).await.unwrap();
        for line in [
            r"SMEMBERS s\x00\xff",
            "HGETALL h",
            "HKEYS h",
            "HVALS h",
            "LRANGE l 0 -1",
            "LRANGE l -9 -2",
            "LRANGE l 5 99",
            "ZRANGE z 0 -1",
            "ZRANGE z -9 -2 WITHSCORES",
            "ZRANGE z 0 -1 REV WITHSCORES",
            "ZREVRANGE z 0 -1 WITHSCORES",
        ] {
            let args = input::parse(line)
                .words
                .into_iter()
                .map(|w| w.bytes)
                .collect::<Vec<_>>();
            let native = session.execute(&args).await.unwrap();
            let mut streamed = Vec::new();
            let request = Request::new(
                &args,
                Settings {
                    threshold: 3,
                    batch_size: 4,
                },
            )
            .unwrap()
            .unwrap();
            crate::safe_read::run(
                &mut session,
                &request,
                &AtomicBool::new(false),
                |_| {},
                |items| {
                    streamed.extend(items);
                    true
                },
                |_| {},
            )
            .await
            .unwrap();
            let mut expected = expected_safe_items(native.clone(), line);
            if line.starts_with('H') || line.starts_with('S') {
                expected.sort_by_cached_key(|v| format!("{v:?}"));
                streamed.sort_by_cached_key(|v| format!("{v:?}"));
            }
            assert_eq!(streamed, expected, "{line} {protocol:?}");
            // A small collection/range retains the original RESP reply shape.
            let small = Request::new(
                &args,
                Settings {
                    threshold: 100,
                    batch_size: 4,
                },
            )
            .unwrap()
            .unwrap();
            let mut direct = Vec::new();
            crate::safe_read::run(
                &mut session,
                &small,
                &AtomicBool::new(false),
                |_| {},
                |items| {
                    direct.extend(items);
                    true
                },
                |_| {},
            )
            .await
            .unwrap();
            assert_eq!(direct, vec![native], "{line}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn safe_reads_cancel_between_pages_and_keep_session_state() {
    use crate::safe_read::{Request, Settings};
    use std::sync::atomic::AtomicBool;

    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    for n in 0..1000 {
        redis::cmd("RPUSH")
            .arg("l")
            .arg(n)
            .query::<()>(&mut connection)
            .unwrap();
        redis::cmd("SADD")
            .arg("s")
            .arg(format!("member:{n}"))
            .query::<()>(&mut connection)
            .unwrap();
    }
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    let id = session
        .execute(&[b"CLIENT".to_vec(), b"ID".to_vec()])
        .await
        .unwrap();
    for line in ["LRANGE l 0 -1", "SMEMBERS s"] {
        let args = input::parse(line)
            .words
            .into_iter()
            .map(|w| w.bytes)
            .collect::<Vec<_>>();
        let request = Request::new(
            &args,
            Settings {
                threshold: 2,
                batch_size: 3,
            },
        )
        .unwrap()
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let mut batches = 0;
        crate::safe_read::run(
            &mut session,
            &request,
            &cancelled,
            |_| {},
            |items| {
                assert_ne!(items, Vec::<Value>::new());
                batches += 1;
                cancelled.store(true, Ordering::Relaxed);
                true
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(batches, 1);
        // A pre-cancelled request cannot issue even its cardinality probe.
        crate::safe_read::run(
            &mut session,
            &request,
            &cancelled,
            |_| {},
            |_| panic!("cancelled output"),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            session
                .execute(&[b"CLIENT".to_vec(), b"ID".to_vec()])
                .await
                .unwrap(),
            id
        );
        for (start, end) in [("MULTI", "DISCARD"), ("WATCH l", "UNWATCH")] {
            session
                .execute(
                    &start
                        .split_whitespace()
                        .map(|s| s.as_bytes().to_vec())
                        .collect::<Vec<_>>(),
                )
                .await
                .unwrap();
            let error = crate::safe_read::run(
                &mut session,
                &request,
                &AtomicBool::new(false),
                |_| {},
                |_| panic!("stateful output"),
                |_| {},
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("unavailable"));
            assert_eq!(
                session.execute(&[end.as_bytes().to_vec()]).await.unwrap(),
                Value::Okay
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn safe_rank_reads_stop_on_shrink_and_do_not_chase_appends() {
    use crate::safe_read::{Request, Settings};
    use std::sync::atomic::AtomicBool;

    let fixture = safe_read_fixture();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "SELECT 2").await;
    let mut connection = fixture.connection();
    redis::cmd("SELECT")
        .arg(2)
        .query::<()>(&mut connection)
        .unwrap();
    for shrink in [false, true] {
        let request = Request::new(
            &[
                b"LRANGE".to_vec(),
                b"l".to_vec(),
                b"0".to_vec(),
                b"-1".to_vec(),
            ],
            Settings {
                threshold: 1,
                batch_size: 4,
            },
        )
        .unwrap()
        .unwrap();
        let mut count = 0;
        let mut batches = 0;
        crate::safe_read::run(
            &mut session,
            &request,
            &AtomicBool::new(false),
            |_| {},
            |items| {
                count += items.len();
                batches += 1;
                if shrink {
                    redis::cmd("DEL")
                        .arg("l")
                        .query::<()>(&mut connection)
                        .unwrap();
                } else {
                    redis::cmd("RPUSH")
                        .arg("l")
                        .arg("new")
                        .query::<()>(&mut connection)
                        .unwrap();
                }
                true
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(count, if shrink { 4 } else { 21 });
        assert_eq!(batches, if shrink { 2 } else { 6 });
    }
    for line in ["SMEMBERS missing", "HGETALL missing", "LRANGE missing 0 -1"] {
        let args = input::parse(line)
            .words
            .into_iter()
            .map(|w| w.bytes)
            .collect::<Vec<_>>();
        let request =
            Request::new(&args, Settings::default()).unwrap().unwrap();
        crate::safe_read::run(
            &mut session,
            &request,
            &AtomicBool::new(false),
            |_| {},
            |items| {
                assert_eq!(items, [Value::Array(vec![])]);
                true
            },
            |_| {},
        )
        .await
        .unwrap();
    }
    let request = Request::new(
        &[b"SMEMBERS".to_vec(), b"h".to_vec()],
        Settings::default(),
    )
    .unwrap()
    .unwrap();
    let error = crate::safe_read::run(
        &mut session,
        &request,
        &AtomicBool::new(false),
        |_| {},
        |_| panic!("wrong type"),
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some("WRONGTYPE"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn safe_probe_failures_never_fall_back_and_bounded_reads_need_no_probe() {
    use crate::safe_read::{Request, Settings};
    use std::sync::atomic::AtomicBool;

    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    redis::cmd("RPUSH")
        .arg("l")
        .arg(&[1, 2, 3, 4, 5, 6])
        .query::<()>(&mut connection)
        .unwrap();
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg("limited")
        .arg("on")
        .arg("nopass")
        .arg("~*")
        .arg("+ping")
        .arg("+lrange")
        .arg("+smembers")
        .arg("+hgetall")
        .arg("+hello")
        .arg("+client")
        .query::<()>(&mut connection)
        .unwrap();
    let mut config = fixture.config.clone();
    config.info = config.info.clone().set_redis_settings(
        config
            .info
            .redis_settings()
            .clone()
            .set_username("limited")
            .set_password(String::new()),
    );
    let mut session = Session::open(config).await.unwrap();
    for line in ["LRANGE l 0 4", "LRANGE l -5 -1"] {
        let args = input::parse(line)
            .words
            .into_iter()
            .map(|w| w.bytes)
            .collect::<Vec<_>>();
        let request =
            Request::new(&args, Settings::default()).unwrap().unwrap();
        let mut items = Vec::new();
        crate::safe_read::run(
            &mut session,
            &request,
            &AtomicBool::new(false),
            |_| {},
            |batch| {
                items.extend(batch);
                true
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0], Value::Array(values) if values.len() == 5));
    }
    for line in ["LRANGE l 0 -1", "SMEMBERS s", "HGETALL h"] {
        let args = input::parse(line)
            .words
            .into_iter()
            .map(|w| w.bytes)
            .collect::<Vec<_>>();
        let request =
            Request::new(&args, Settings::default()).unwrap().unwrap();
        let error = crate::safe_read::run(
            &mut session,
            &request,
            &AtomicBool::new(false),
            |_| {},
            |_| panic!("failed probe must not execute original command"),
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), Some("NOPERM"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn worker_shows_server_errors_without_library_context() {
    use crate::worker::{Event, Workers};

    let fixture = RedisFixture::new();
    for protocol in
        [redis::ProtocolVersion::RESP2, redis::ProtocolVersion::RESP3]
    {
        let mut config = fixture.config.clone();
        config.info = config.info.clone().set_redis_settings(
            config.info.redis_settings().clone().set_protocol(protocol),
        );
        let workers = Workers::start(Session::open(config).await.unwrap());
        assert!(matches!(
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Event::Connected { .. }
        ));
        assert_eq!(
            worker_command(&workers, "SET d sd d d d d"),
            ["(error) syntax error"]
        );
        assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn worker_displays_idle_invalidations_and_preserves_session_state() {
    use crate::worker::{Event, Workers};

    let fixture = RedisFixture::new();
    let mut writer = fixture.connection();
    for show_pushes in [true, false] {
        let mut config = fixture.config.clone();
        config.show_pushes = show_pushes;
        let workers = Workers::start(Session::open(config).await.unwrap());
        let Event::Connected { client_id, .. } =
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected connected event");
        };
        // Exercise a protocol change on the existing connection too.
        worker_command(&workers, "HELLO 3");
        worker_command(&workers, "SET foo bar");
        worker_command(&workers, "CLIENT TRACKING ON");
        worker_command(&workers, "GET foo");
        worker_command(&workers, "WATCH unrelated");
        redis::cmd("SET")
            .arg("foo")
            .arg("updated")
            .query::<()>(&mut writer)
            .unwrap();
        if show_pushes {
            let Event::Push(lines) =
                workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
            else {
                panic!("expected invalidation without submitting a command");
            };
            assert_eq!(lines, ["-> invalidate: 'foo'"]);
        } else {
            assert!(
                workers
                    .events
                    .recv_timeout(Duration::from_millis(350))
                    .is_err()
            );
        }
        assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
        worker_command(&workers, "MULTI");
        assert!(
            workers
                .events
                .recv_timeout(Duration::from_millis(350))
                .is_err()
        );
        assert_eq!(worker_command(&workers, "PING"), ["QUEUED"]);
        assert_eq!(worker_command(&workers, "EXEC"), ["1) PONG"]);
        if show_pushes {
            redis::cmd("FLUSHDB").query::<()>(&mut writer).unwrap();
            let Event::Push(lines) =
                workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
            else {
                panic!("expected cache-wide invalidation");
            };
            assert_eq!(lines, ["-> invalidate: (nil)"]);
        }
        worker_command(&workers, "MULTI");
        assert_eq!(worker_command(&workers, "INCR abandoned"), ["QUEUED"]);
        // Idle disconnection reconnects without a failure event or command replay.
        redis::cmd("CLIENT")
            .arg("KILL")
            .arg("ID")
            .arg(client_id.unwrap())
            .query::<i64>(&mut writer)
            .unwrap();
        assert!(matches!(
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Event::Connected { .. }
        ));
        assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
        assert_eq!(worker_command(&workers, "GET abandoned"), ["(nil)"]);
    }
}

#[test]
fn live_metadata_typed_scan_binary_keys_and_estimates() {
    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    let catalog = Catalog::load(&mut connection);
    assert!(catalog.commands["LRANGE"].live_docs);
    assert!(catalog.commands.contains_key("XGROUP CREATE"));
    let help = catalog.help(&input::context("LRANGE k ", 9));
    assert!(help.iter().any(|line| line.contains("start")));
    for key in [b"list:a".as_slice(), b"list: b\xff", b"list:[x]*"] {
        redis::cmd("RPUSH")
            .arg(key)
            .arg(&["a", "b", "c"])
            .query::<i64>(&mut connection)
            .unwrap();
    }
    redis::cmd("SET")
        .arg("list:string")
        .arg("v")
        .query::<()>(&mut connection)
        .unwrap();
    let state = scan::discover(
        &mut connection,
        b"list:",
        Some("list"),
        Discovery::default(),
        &Limits::default(),
        || false,
    );
    assert!(state.complete);
    assert_eq!(state.names.len(), 3);
    assert!(state.names.contains(b"list: b\xff".as_slice()));
    let state = scan::discover(
        &mut connection,
        b"list:[x]*",
        Some("list"),
        Discovery::default(),
        &Limits::default(),
        || false,
    );
    assert_eq!(state.names.len(), 1);
    let args = input::parse("LRANGE list:a 0 -1")
        .words
        .into_iter()
        .map(|w| w.bytes)
        .collect::<Vec<_>>();
    assert_eq!(estimate::estimate(&mut connection, &args), Some(3));
    let unknown = input::parse("LRANGE list:string 0 -1")
        .words
        .into_iter()
        .map(|w| w.bytes)
        .collect::<Vec<_>>();
    assert_eq!(estimate::estimate(&mut connection, &unknown), None);
}

#[test]
fn size_hints_use_live_key_specs_and_typed_counts() {
    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    let catalog = Catalog::load(&mut connection);
    redis::cmd("SADD")
        .arg("s1")
        .arg(&["a", "b", "c"])
        .query::<i64>(&mut connection)
        .unwrap();
    redis::cmd("SADD")
        .arg("s2")
        .arg(&["c", "d"])
        .query::<i64>(&mut connection)
        .unwrap();
    redis::cmd("SET")
        .arg("str")
        .arg("hello")
        .exec(&mut connection)
        .unwrap();
    for (line, expected) in [
        ("SMEMBERS s1", Some((3, "[3 members]"))),
        ("SUNION s1 s2 missing", Some((5, "[≤5 members]"))),
        ("SINTER s1 s2", Some((2, "[≤2 members]"))),
        ("GET str", Some((5, "[5 bytes]"))),
        ("SMEMBERS str", None),
    ] {
        let args: Vec<_> = input::parse(line)
            .words
            .into_iter()
            .map(|w| w.bytes)
            .collect();
        let (command, _) = catalog.resolve(&args).unwrap();
        let keys = command.accessed_keys(&args).unwrap();
        let hint =
            estimate::size_hint(&mut connection, &command.name, &args, &keys)
                .ok()
                .flatten();
        assert_eq!(
            hint.as_ref().map(|hint| (hint.count, hint.label.as_str())),
            expected,
            "{line}"
        );
    }
}

async fn execute(session: &mut Session, line: &str) -> Value {
    let args = input::parse(line)
        .words
        .into_iter()
        .map(|w| w.bytes)
        .collect::<Vec<_>>();
    session.execute(&args).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn keys_hint_worker_uses_selected_db_and_restarts_during_long_ticks() {
    use crate::worker::{Assistance, Event, Workers};
    let fixture = RedisFixture::new();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "SELECT 2").await;
    let config = session.config.clone();
    let mut connection = config.connect_auxiliary().unwrap();
    let mut pipe = redis::pipe();
    for index in 0..200 {
        pipe.cmd("SET").arg(format!("s:{index}")).arg("v").ignore();
    }
    pipe.query::<()>(&mut connection).unwrap();
    let workers = Workers::start(session);
    assert!(matches!(
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
        Event::Connected { .. }
    ));
    let request = |pattern: &[u8], count, tick| {
        workers
            .assistance
            .send(Assistance::KeysHint {
                generation: workers.current(),
                config: config.clone(),
                line: format!("KEYS {}", input::quote(pattern)),
                pattern: pattern.to_vec(),
                count,
                tick,
                progress: true,
            })
            .unwrap();
    };
    let receive = || {
        let Event::SizeHinted {
            generation, hint, ..
        } = workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected a hint");
        };
        assert_eq!(generation, workers.current());
        hint
    };
    request(b"s*", 1, Duration::from_secs(60));
    assert_eq!(receive().unwrap().label, "[~0/200 keys; scanning]");
    assert!(receive().unwrap().label.ends_with("/200 keys; scanning]"));
    workers.invalidate();
    request(b"*", 1, Duration::from_secs(60));
    assert_eq!(receive().unwrap().label, "[~200 keys]");
    request(b"s*", 1000, Duration::from_millis(1));
    assert_eq!(receive().unwrap().label, "[~0/200 keys; scanning]");
    assert_eq!(receive().unwrap().label, "[~200/200 keys]");
    request(b"missing*", 1000, Duration::from_millis(1));
    assert_eq!(receive().unwrap().label, "[~0/200 keys; scanning]");
    assert_eq!(receive().unwrap().label, "[~0/200 keys]");
    // Refreshes replace the hint with the final count only.
    workers
        .assistance
        .send(Assistance::KeysHint {
            generation: workers.current(),
            config: config.clone(),
            line: "KEYS s*".into(),
            pattern: b"s*".to_vec(),
            count: 10,
            tick: Duration::from_millis(1),
            progress: false,
        })
        .unwrap();
    let Event::SizeHinted { hint, done, .. } =
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    else {
        panic!("expected a hint");
    };
    assert!(done);
    assert_eq!(hint.unwrap().label, "[~200/200 keys]");
    redis::cmd("ACL")
        .arg(&["SETUSER", "default", "-scan"])
        .query::<()>(&mut connection)
        .unwrap();
    request(b"s*", 1000, Duration::from_millis(1));
    assert_eq!(receive().unwrap().label, "[~0/200 keys; scanning]");
    assert!(receive().is_none(), "failed scans clear partial progress");
    assert_eq!(worker_command(&workers, "DBSIZE"), ["(integer) 200"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn session_database_transaction_and_background_isolation() {
    let fixture = RedisFixture::new();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "SELECT 2").await;
    execute(&mut session, "RPUSH list:db2 x").await;
    assert_eq!(session.config.info.redis_settings().db(), 2);
    let mut auxiliary = session.config.connect_auxiliary().unwrap();
    execute(&mut session, "MULTI").await;
    assert!(!session.assistance_allowed());
    execute(&mut session, "SELECT 3").await;
    execute(&mut session, "SET k v").await;
    let scan = scan::discover(
        &mut auxiliary,
        b"list:",
        Some("list"),
        Discovery::default(),
        &Limits::default(),
        || false,
    );
    assert_eq!(scan.names.len(), 1);
    let Value::Array(replies) = execute(&mut session, "EXEC").await else {
        panic!("expected EXEC array")
    };
    assert_eq!(
        replies.len(),
        2,
        "auxiliary SCAN must not enter transaction"
    );
    assert_eq!(session.config.info.redis_settings().db(), 3);
    assert!(session.assistance_allowed());
    execute(&mut session, "WATCH k").await;
    assert!(!session.assistance_allowed());
    execute(&mut session, "UNWATCH").await;
    assert!(session.assistance_allowed());
    execute(&mut session, "MULTI").await;
    execute(&mut session, "SELECT 4").await;
    execute(&mut session, "DISCARD").await;
    assert_eq!(session.config.info.redis_settings().db(), 3);
}

#[test]
fn restricted_introspection_keeps_manual_execution_available() {
    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    redis::cmd("ACL")
        .arg(&[
            "SETUSER", "limited", "on", "nopass", "~*", "+@all", "-command",
        ])
        .query::<()>(&mut connection)
        .unwrap();
    let mut config = fixture.config.clone();
    config.info = config.info.clone().set_redis_settings(
        config.info.redis_settings().clone().set_username("limited"),
    );
    config.info = config.info.clone().set_redis_settings(
        config
            .info
            .redis_settings()
            .clone()
            .set_password(String::new()),
    );
    let mut connection = config.connect_auxiliary().unwrap();
    let catalog = Catalog::load(&mut connection);
    assert_ne!(catalog.notices, [] as [std::string::String; 0]);
    assert!(!catalog.commands["LRANGE"].live_docs);
    assert!(
        command(&[b"PING".to_vec()])
            .query::<String>(&mut connection)
            .is_ok()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn exec_runtime_errors_preserve_successful_database_changes() {
    let fixture = RedisFixture::new();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "MULTI").await;
    execute(&mut session, "SELECT 2").await;
    execute(&mut session, "SET key value").await;
    execute(&mut session, "LPUSH key wrong-type").await;
    let Value::Array(replies) = execute(&mut session, "EXEC").await else {
        panic!("EXEC must preserve individual replies")
    };
    assert_eq!(replies.len(), 3);
    assert!(matches!(replies[2], Value::ServerError(_)));
    assert_eq!(session.config.info.redis_settings().db(), 2);
    assert!(session.assistance_allowed());
}

#[test]
fn getkeys_fallback_does_not_execute_and_distinguishes_equal_values() {
    let fixture = RedisFixture::new();
    let mut connection = fixture.connection();
    let args = input::parse("MSET same same")
        .words
        .into_iter()
        .map(|w| w.bytes)
        .collect::<Vec<_>>();
    assert_eq!(
        crate::metadata::probe_key_position(&mut connection, &args, 1),
        Some(true)
    );
    assert_eq!(
        crate::metadata::probe_key_position(&mut connection, &args, 2),
        Some(false)
    );
    assert_eq!(
        redis::cmd("DBSIZE").query::<i64>(&mut connection).unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn authentication_changes_and_resp3_subscription_acknowledgment() {
    let fixture = RedisFixture::new();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "ACL SETUSER alice on >secret ~* &* +@all").await;
    execute(&mut session, "AUTH alice secret").await;
    assert_eq!(
        session.config.info.redis_settings().username(),
        Some("alice")
    );
    assert!(session.config.connect_auxiliary().is_ok());
    execute(&mut session, "HELLO 3").await;
    let reply = execute(&mut session, "SUBSCRIBE updates").await;
    assert!(matches!(reply, Value::Push { .. }));
    assert!(!session.assistance_allowed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unsubscribe_acknowledgments_stay_aligned_with_later_replies() {
    let fixture = RedisFixture::new();
    for protocol in ["HELLO 2", "HELLO 3"] {
        let mut session = Session::open(fixture.config.clone()).await.unwrap();
        execute(&mut session, protocol).await;
        for line in [
            "UNSUBSCRIBE",
            "PUNSUBSCRIBE",
            "SUNSUBSCRIBE",
            "UNSUBSCRIBE a b c",
        ] {
            // A RESP3 acknowledgment is a push, but it is still this reply.
            tokio::time::timeout(
                Duration::from_secs(2),
                execute(&mut session, line),
            )
            .await
            .expect("unsubscribe must not wait for another reply");
            assert_eq!(
                execute(&mut session, "ECHO next").await,
                Value::BulkString(b"next".to_vec()),
                "{protocol}: {line}"
            );
        }
        assert!(session.assistance_allowed());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn subscriptions_keep_the_session_and_all_replies() {
    let fixture = RedisFixture::new();
    let mut publisher = fixture.connection();
    for protocol in [2, 3] {
        let mut session = Session::open(fixture.config.clone()).await.unwrap();
        execute(&mut session, "CLIENT SETNAME streaming-test").await;
        execute(&mut session, "SELECT 2").await;
        let Value::Int(id) = execute(&mut session, "CLIENT ID").await else {
            panic!("expected client id");
        };
        execute(&mut session, &format!("HELLO {protocol}")).await;
        let mut replies = Vec::new();
        let last = session
            .execute_with_push(
                &[b"SUBSCRIBE".to_vec(), b"first".to_vec(), b"second".to_vec()],
                |reply| replies.push(reply.clone()),
            )
            .await
            .unwrap();
        replies.push(last);
        assert_eq!(replies.len(), 2);
        for (reply, channel, count) in replies
            .into_iter()
            .zip([b"first".as_slice(), b"second"])
            .zip(1..)
            .map(|((reply, channel), count)| (reply, channel, count))
        {
            let data = match reply {
                Value::Array(values) => {
                    assert_eq!(protocol, 2);
                    values
                }
                Value::Push {
                    kind: redis::PushKind::Subscribe,
                    data,
                } => {
                    assert_eq!(protocol, 3);
                    data
                }
                other => panic!("unexpected subscription reply: {other:?}"),
            };
            assert_eq!(
                &data[data.len() - 2..],
                &[Value::BulkString(channel.to_vec()), Value::Int(count)]
            );
        }
        let clients: String = redis::cmd("CLIENT")
            .arg("LIST")
            .query(&mut publisher)
            .unwrap();
        let client = clients
            .lines()
            .find(|line| line.starts_with(&format!("id={id} ")))
            .unwrap();
        assert!(
            client.contains("name=streaming-test ")
                && client.contains("db=2 ")
                && client.contains("sub=2 ")
        );
        redis::cmd("PUBLISH")
            .arg("second")
            .arg(b"a\x00\xff")
            .query::<i64>(&mut publisher)
            .unwrap();
        let reply = tokio::time::timeout(
            Duration::from_secs(2),
            session.connection.recv_response(),
        )
        .await
        .unwrap()
        .unwrap();
        let data = match reply {
            Value::Array(data) | Value::Push { data, .. } => data,
            other => panic!("unexpected message: {other:?}"),
        };
        assert_eq!(
            data.last(),
            Some(&Value::BulkString(b"a\x00\xff".to_vec()))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn subscribed_commands_and_messages_keep_their_replies() {
    let fixture = RedisFixture::new();
    let mut publisher = fixture.connection();
    for protocol in [2, 3] {
        for (subscribe, unsubscribe, publish) in [
            ("SUBSCRIBE", "UNSUBSCRIBE", "PUBLISH"),
            ("PSUBSCRIBE", "PUNSUBSCRIBE", "PUBLISH"),
            ("SSUBSCRIBE", "SUNSUBSCRIBE", "SPUBLISH"),
        ] {
            let mut session =
                Session::open(fixture.config.clone()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                execute(&mut session, &format!("HELLO {protocol}")).await;
                execute(
                    &mut session,
                    &format!(r"{subscribe} a b a '\x00\xff'"),
                )
                .await;
                assert!(session.subscribed());
                assert!(!session.streaming);
                assert!(!session.assistance_allowed());
                redis::cmd(publish)
                    .arg("a")
                    .arg("before-subscribe")
                    .query::<i64>(&mut publisher)
                    .unwrap();
                let mut pushes = Vec::new();
                session
                    .execute_with_push(
                        &[
                            subscribe.as_bytes().to_vec(),
                            b"c".to_vec(),
                            b"d".to_vec(),
                        ],
                        |reply| pushes.push(reply.clone()),
                    )
                    .await
                    .unwrap();
                assert_eq!(pushes.len(), 2, "message and first acknowledgment");
                let data = match &pushes[0] {
                    Value::Array(data) | Value::Push { data, .. } => data,
                    other => panic!("unexpected message: {other:?}"),
                };
                assert_eq!(
                    data.last(),
                    Some(&Value::BulkString(b"before-subscribe".to_vec()))
                );
                let reply = session
                    .execute(&[b"GET".to_vec(), b"missing".to_vec()])
                    .await;
                if protocol == 2 {
                    assert_eq!(reply.unwrap_err().code(), Some("ERR"));
                } else {
                    assert_eq!(reply.unwrap(), Value::Nil);
                }
                let pong = execute(&mut session, "PING marker").await;
                if protocol == 2 {
                    assert_eq!(
                        pong,
                        Value::Array(vec![
                            Value::BulkString(b"pong".to_vec()),
                            Value::BulkString(b"marker".to_vec()),
                        ])
                    );
                } else {
                    assert_eq!(pong, Value::BulkString(b"marker".to_vec()));
                }
                execute(&mut session, &format!("{unsubscribe} a absent a"))
                    .await;
                assert!(session.subscribed());
                execute(&mut session, unsubscribe).await;
                assert!(!session.subscribed());
                assert!(session.assistance_allowed());
                assert_eq!(
                    execute(&mut session, "ECHO next").await,
                    Value::BulkString(b"next".to_vec())
                );
            })
            .await
            .expect("subscription acknowledgments must not hang");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unsubscribe_preserves_other_subscription_types_and_reset_clears_them()
{
    let fixture = RedisFixture::new();
    for protocol in [2, 3] {
        let mut session = Session::open(fixture.config.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            execute(&mut session, &format!("HELLO {protocol}")).await;
            for final_command in ["SUNSUBSCRIBE", "RESET"] {
                for line in
                    ["SUBSCRIBE a b", "PSUBSCRIBE a* b*", "SSUBSCRIBE c d"]
                {
                    execute(&mut session, line).await;
                }
                for line in ["UNSUBSCRIBE", "UNSUBSCRIBE", "PUNSUBSCRIBE"] {
                    execute(&mut session, line).await;
                    assert!(session.subscribed());
                    assert!(!session.assistance_allowed());
                }
                execute(&mut session, final_command).await;
                assert!(!session.subscribed());
                assert!(session.assistance_allowed());
                assert_eq!(
                    execute(&mut session, "PING").await,
                    Value::SimpleString("PONG".into())
                );
            }
            assert!(session.execute(&[b"SUBSCRIBE".to_vec()]).await.is_err());
            assert!(!session.subscribed());
        })
        .await
        .expect("mixed subscriptions must not hang");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn queued_subscriptions_drain_all_acknowledgments() {
    let fixture = RedisFixture::new();
    for protocol in [2, 3] {
        let mut session = Session::open(fixture.config.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            execute(&mut session, &format!("HELLO {protocol}")).await;
            execute(&mut session, "MULTI").await;
            for line in [
                "SUBSCRIBE a b a",
                "PSUBSCRIBE p q",
                "UNSUBSCRIBE",
                "PUNSUBSCRIBE",
                "SUBSCRIBE c d",
            ] {
                assert_eq!(
                    execute(&mut session, line).await,
                    Value::SimpleString("QUEUED".into())
                );
                assert!(!session.subscribed());
            }
            let Value::Array(replies) = execute(&mut session, "EXEC").await
            else {
                panic!("expected EXEC replies");
            };
            assert_eq!(replies.len(), 5);
            assert!(session.subscribed());
            assert!(!session.transaction);
            execute(&mut session, "UNSUBSCRIBE").await;
            assert!(session.assistance_allowed());
            assert_eq!(
                execute(&mut session, "ECHO aligned").await,
                Value::BulkString(b"aligned".to_vec())
            );
            if protocol == 3 {
                execute(&mut session, "SUBSCRIBE a b").await;
                execute(&mut session, "MULTI").await;
                execute(&mut session, "UNSUBSCRIBE").await;
                execute(&mut session, "GET absent").await;
                execute(&mut session, "PSUBSCRIBE x y").await;
                let Value::Array(replies) = execute(&mut session, "EXEC").await
                else {
                    panic!("expected subscribed EXEC replies");
                };
                assert_eq!(replies.len(), 3);
                assert_eq!(replies[1], Value::Nil);
                assert!(session.subscribed());
                execute(&mut session, "PUNSUBSCRIBE").await;
                assert!(session.assistance_allowed());
                assert_eq!(
                    execute(&mut session, "PING").await,
                    Value::SimpleString("PONG".into())
                );
            }
        })
        .await
        .expect("queued subscriptions must not hang");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn monitor_keeps_the_session() {
    let fixture = RedisFixture::new();
    let mut publisher = fixture.connection();
    let mut session = Session::open(fixture.config.clone()).await.unwrap();
    execute(&mut session, "CLIENT SETNAME monitor-test").await;
    let Value::Int(id) = execute(&mut session, "CLIENT ID").await else {
        panic!("expected client id");
    };
    assert_eq!(execute(&mut session, "MONITOR").await, Value::Okay);
    redis::cmd("ECHO")
        .arg("monitor-marker")
        .query::<String>(&mut publisher)
        .unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        session.connection.recv_response(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(reply, Value::SimpleString(line) if line.contains("monitor-marker"))
    );
    let clients: String = redis::cmd("CLIENT")
        .arg("LIST")
        .query(&mut publisher)
        .unwrap();
    let client = clients
        .lines()
        .find(|line| line.starts_with(&format!("id={id} ")))
        .unwrap();
    assert!(
        client.contains("name=monitor-test ")
            && client.split_whitespace().any(|field| field
                .strip_prefix("flags=")
                .is_some_and(|flags| flags.contains('O'))),
        "{client}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn monitor_output_and_cancellation_reconnect_quietly() {
    use crate::worker::{Event, Workers};

    let fixture = RedisFixture::new();
    let mut publisher = fixture.connection();
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg("default")
        .arg("-client|id")
        .arg("-client|kill")
        .query::<()>(&mut publisher)
        .unwrap();
    for protocol in
        [redis::ProtocolVersion::RESP2, redis::ProtocolVersion::RESP3]
    {
        let mut config = fixture.config.clone();
        config.info = config.info.clone().set_redis_settings(
            config.info.redis_settings().clone().set_protocol(protocol),
        );
        let workers = Workers::start(Session::open(config).await.unwrap());
        assert!(matches!(
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Event::Connected {
                client_id: None,
                ..
            }
        ));
        assert_eq!(worker_command(&workers, "SELECT 2"), ["OK"]);
        assert_eq!(worker_command(&workers, "MONITOR"), ["OK"]);
        redis::cmd("ECHO")
            .arg(b"monitor \"quote\"\\\n\xff".as_slice())
            .query::<Vec<u8>>(&mut publisher)
            .unwrap();
        let Event::Output(lines) =
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected monitor output");
        };
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with(|c: char| c.is_ascii_digit()),
            "{lines:?}"
        );
        assert!(
            lines[0].ends_with(r#""ECHO" "monitor \"quote\"\\\n\xff""#),
            "{lines:?}"
        );
        workers.cancel.notify_one();
        let Event::Connected { config, .. } =
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!(
                "cancellation must reconnect without errors or handshake output"
            );
        };
        assert_eq!(config.info.redis_settings().db(), 2);
        assert_eq!(config.info.redis_settings().protocol(), protocol);
        assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn interrupted_commands_reconnect_without_replay() {
    use crate::worker::{Event, Execution, Workers};

    let fixture = RedisFixture::new();
    let mut writer = fixture.connection();
    for cancel in [true, false] {
        let workers = Workers::start(
            Session::open(fixture.config.clone()).await.unwrap(),
        );
        let Event::Connected { client_id, .. } =
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected connection");
        };
        workers
            .execution
            .send(Execution::Run(vec![
                b"BLPOP".to_vec(),
                b"pending".to_vec(),
                b"0".to_vec(),
            ]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let clients: String =
                redis::cmd("CLIENT").arg("LIST").query(&mut writer).unwrap();
            if clients.lines().any(|line| {
                line.starts_with(&format!("id={} ", client_id.unwrap()))
                    && line.contains("cmd=blpop")
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "BLPOP did not start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if cancel {
            workers.cancel.notify_one();
        } else {
            redis::cmd("CLIENT")
                .arg("KILL")
                .arg("ID")
                .arg(client_id.unwrap())
                .query::<i64>(&mut writer)
                .unwrap();
            assert!(matches!(
                workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
                Event::Executed {
                    connected: false,
                    ..
                }
            ));
        }
        assert!(matches!(
            workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Event::Connected { .. }
        ));
        redis::cmd("RPUSH")
            .arg("pending")
            .arg("untouched")
            .query::<i64>(&mut writer)
            .unwrap();
        assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
        let item: String = redis::cmd("LPOP")
            .arg("pending")
            .query(&mut writer)
            .unwrap();
        assert_eq!(item, "untouched");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn failed_reconnect_retries_only_on_new_requests() {
    use crate::worker::{Event, Execution, Workers};

    let fixture = RedisFixture::new();
    let mut writer = fixture.connection();
    let workers =
        Workers::start(Session::open(fixture.config.clone()).await.unwrap());
    let Event::Connected { client_id, .. } =
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    else {
        panic!("expected connection");
    };
    let socket = fixture.path.join("redis.sock");
    let unavailable = fixture.path.join("unavailable.sock");
    std::fs::rename(&socket, &unavailable).unwrap();
    redis::cmd("CLIENT")
        .arg("KILL")
        .arg("ID")
        .arg(client_id.unwrap())
        .query::<i64>(&mut writer)
        .unwrap();
    assert!(
        matches!(workers.events.recv_timeout(Duration::from_secs(3)).unwrap(), Event::Failed(message) if message.contains("Reconnect failed"))
    );
    assert!(
        workers
            .events
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    workers
        .execution
        .send(Execution::Run(vec![b"INCR".to_vec(), b"counter".to_vec()]))
        .unwrap();
    assert!(matches!(
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
        Event::Failed(_)
    ));
    std::fs::rename(&unavailable, &socket).unwrap();
    workers
        .execution
        .send(Execution::Run(vec![b"PING".to_vec()]))
        .unwrap();
    assert!(matches!(
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap(),
        Event::Connected { .. }
    ));
    assert!(
        matches!(workers.events.recv_timeout(Duration::from_secs(3)).unwrap(), Event::Executed { lines, .. } if lines == ["PONG"])
    );
    assert_eq!(worker_command(&workers, "GET counter"), ["(nil)"]);
    assert_eq!(worker_command(&workers, "INCR counter"), ["(integer) 1"]);
}

#[test]
fn tls_has_a_crypto_provider() {
    let _ = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn authentication_reloads_metadata_and_defers_refresh_during_watch() {
    use crate::worker::{Event, Workers};
    let fixture = RedisFixture::new();
    let mut admin = fixture.connection();
    redis::cmd("CONFIG")
        .arg(&["SET", "requirepass", "secret"])
        .query::<()>(&mut admin)
        .unwrap();
    redis::cmd("ACL")
        .arg(&[
            "SETUSER", "limited", "on", ">secret", "~*", "+@all", "-command",
        ])
        .query::<()>(&mut admin)
        .unwrap();
    let session = Session::open(fixture.config.clone()).await.unwrap();
    let workers = Workers::start(session);
    let Event::Connected { catalog, .. } =
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    else {
        panic!("expected startup catalog")
    };
    assert_eq!(catalog.notices.len(), 1);
    assert!(catalog.notices[0].contains("Authentication required"));
    assert!(!catalog.commands["GET"].live_docs);
    assert!(
        worker_command(&workers, "AUTH wrong")[0]
            .contains("invalid username-password")
    );
    assert!(workers.events.try_recv().is_err());
    for command in ["AUTH secret", "HELLO 3 AUTH default secret"] {
        worker_command(&workers, command);
        let Event::Connected {
            catalog,
            client_id,
            config,
        } = workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
        else {
            panic!("expected refreshed catalog")
        };
        assert!(catalog.notices.is_empty(), "{:?}", catalog.notices);
        assert!(catalog.commands["GET"].live_docs);
        assert!(client_id.is_some());
        assert_eq!(
            redis::cmd("PING")
                .query::<String>(&mut config.connect_auxiliary().unwrap())
                .unwrap(),
            "PONG"
        );
    }
    worker_command(&workers, "WATCH key");
    worker_command(&workers, "AUTH limited secret");
    worker_command(&workers, "PING");
    worker_command(&workers, "UNWATCH");
    let Event::Connected { catalog, .. } =
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    else {
        panic!("expected deferred catalog")
    };
    assert!(!catalog.commands["GET"].live_docs);
    assert!(
        catalog
            .notices
            .iter()
            .any(|notice| notice.contains("COMMAND unavailable"))
    );
    assert!(
        !catalog
            .notices
            .iter()
            .any(|notice| notice.contains("Authentication required"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn only_successful_authentication_is_saved_including_exec_and_hello() {
    use crate::auth::{SaveAuth, Store};
    let fixture = RedisFixture::new();
    let mut admin = fixture.connection();
    redis::cmd("ACL")
        .arg(&["SETUSER", "alice", "on", ">AUTH", "~*", "+@all"])
        .query::<()>(&mut admin)
        .unwrap();
    let path = fixture.path.join("auth.toml");
    let mut config = fixture.config.clone();
    config.auth_store = Some(Store::plaintext(path.clone(), SaveAuth::Local));
    let mut session = Session::open(config).await.unwrap();
    assert!(!path.exists());
    let args = input::parse("AUTH alice wrong")
        .words
        .into_iter()
        .map(|word| word.bytes)
        .collect::<Vec<_>>();
    assert!(session.execute(&args).await.is_err());
    assert_eq!(session.auth_revision, 0);
    assert!(!path.exists());
    execute(&mut session, "MULTI").await;
    execute(&mut session, "AUTH alice AUTH").await;
    assert!(!path.exists());
    execute(&mut session, "DISCARD").await;
    assert!(!path.exists());
    execute(&mut session, "MULTI").await;
    execute(&mut session, "AUTH alice AUTH").await;
    execute(&mut session, "EXEC").await;
    assert_eq!(session.auth_revision, 1);
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(before.contains("alice"));
    execute(&mut session, "HELLO 3 SETNAME AUTH AUTH alice AUTH").await;
    assert_eq!(session.auth_revision, 2);
    assert_eq!(session.config.name.as_deref(), Some("AUTH"));
    assert_eq!(
        session.config.info.redis_settings().username(),
        Some("alice")
    );
    assert_eq!(
        session.config.info.redis_settings().password(),
        Some("AUTH")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    execute(&mut session, "HELLO 3 SETNAME AUTH").await;
    assert_eq!(session.auth_revision, 2);
    execute(&mut session, "RESET").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert!(session.config.info.redis_settings().password().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn failed_saves_and_binary_credentials_do_not_break_authentication() {
    use crate::auth::{SaveAuth, Store};
    let fixture = RedisFixture::new();
    let mut admin = fixture.connection();
    redis::cmd("ACL")
        .arg(&["SETUSER", "alice", "on", ">secret", "~*", "+@all"])
        .arg(b">\xff")
        .query::<()>(&mut admin)
        .unwrap();
    let path = fixture.path.join("auth.toml");
    std::fs::write(&path, "[broken").unwrap();
    let mut config = fixture.config.clone();
    config.auth_store = Some(Store::plaintext(path.clone(), SaveAuth::Always));
    let mut session = Session::open(config).await.unwrap();
    execute(&mut session, "AUTH alice secret").await;
    assert!(
        session
            .notices
            .pop()
            .unwrap()
            .contains("could not be saved")
    );
    assert_eq!(
        execute(&mut session, "PING").await,
        Value::SimpleString("PONG".into())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken");
    std::fs::remove_file(&path).unwrap();
    session
        .execute(&[b"AUTH".to_vec(), b"alice".to_vec(), vec![0xff]])
        .await
        .unwrap();
    assert!(!path.exists());
    assert!(session.config.info.redis_settings().password().is_none());
    assert!(session.config.connect_auxiliary().is_err());
    assert!(Session::open(session.config.clone()).await.is_err());
    assert_eq!(
        execute(&mut session, "PING").await,
        Value::SimpleString("PONG".into())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn switching_preserves_live_session_on_failures_and_state_guards() {
    let source = RedisFixture::new();
    let target = RedisFixture::new();
    let mut session = Session::open(source.config.clone()).await.unwrap();
    let id = session
        .execute(&[b"CLIENT".to_vec(), b"ID".to_vec()])
        .await
        .unwrap();
    redis::cmd("CONFIG")
        .arg("SET")
        .arg("requirepass")
        .arg("target-secret")
        .query::<()>(&mut target.connection())
        .unwrap();
    let mut wrong = target.config.clone();
    wrong.info = wrong.info.clone().set_redis_settings(
        wrong.info.redis_settings().clone().set_password("wrong"),
    );
    assert!(session.switch(wrong).await.is_err());
    assert_eq!(
        session
            .execute(&[b"CLIENT".to_vec(), b"ID".to_vec()])
            .await
            .unwrap(),
        id
    );
    for begin in [
        vec![b"MULTI".to_vec()],
        vec![b"WATCH".to_vec(), b"key".to_vec()],
    ] {
        session.execute(&begin).await.unwrap();
        assert!(session.switch(target.config.clone()).await.is_err());
        let end = if session.transaction {
            b"DISCARD".to_vec()
        } else {
            b"UNWATCH".to_vec()
        };
        session.execute(&[end]).await.unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut hanging = source.config.clone();
    hanging.info = ("127.0.0.1", port).into_connection_info().unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(30),
            session.switch(hanging)
        )
        .await
        .is_err()
    );
    assert_eq!(
        session
            .execute(&[b"CLIENT".to_vec(), b"ID".to_vec()])
            .await
            .unwrap(),
        id
    );
    let mut good = target.config.clone();
    good.info = good.info.clone().set_redis_settings(
        good.info
            .redis_settings()
            .clone()
            .set_password("target-secret")
            .set_db(3),
    );
    session.switch(good).await.unwrap();
    assert_eq!(session.config.info.addr(), target.config.info.addr());
    assert_eq!(session.config.info.redis_settings().db(), 3);
    assert_eq!(
        session.execute(&[b"PING".to_vec()]).await.unwrap(),
        Value::SimpleString("PONG".into())
    );
}

fn unused_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn worker_switches_named_instances_and_back_with_metadata_and_database() {
    use crate::worker::{Event, Execution, Workers};
    use std::sync::Arc;
    let source = RedisFixture::new();
    let port = unused_tcp_port();
    let target = RedisFixture::with_args(&["--port", &port.to_string()]);
    let settings = crate::config::Settings::parse(&format!(
        "[instances.qa]\nport = {port}\ndb = 3\nresp = 3"
    ))
    .unwrap();
    let navigation = Arc::new(crate::navigation::Navigation {
        settings: settings.navigation,
        instances: settings.instances,
        resp: settings.resp,
    });
    let workers =
        Workers::start(Session::open(source.config.clone()).await.unwrap());
    assert!(matches!(
        workers.events.recv().unwrap(),
        Event::Connected { .. }
    ));
    let id = worker_command(&workers, "CLIENT ID");
    let connect = |name: &str| {
        workers
            .execution
            .send(Execution::Connect {
                args: vec![name.into()],
                navigation: Arc::clone(&navigation),
            })
            .unwrap();
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    };
    assert!(matches!(
        connect("unknown"),
        Event::Executed {
            connected: true,
            ..
        }
    ));
    assert_eq!(worker_command(&workers, "CLIENT ID"), id);
    let Event::Connected {
        config, catalog, ..
    } = connect("qa")
    else {
        panic!("expected connection")
    };
    assert_eq!(config.info.redis_settings().db(), 3);
    assert_eq!(
        config.info.redis_settings().protocol(),
        redis::ProtocolVersion::RESP3
    );
    assert!(catalog.commands.contains_key("GET"));
    assert_eq!(
        worker_command(&workers, "SET navigation-test target"),
        ["OK"]
    );
    let mut connection = target.connection();
    redis::cmd("SELECT")
        .arg(3)
        .query::<()>(&mut connection)
        .unwrap();
    assert_eq!(
        redis::cmd("GET")
            .arg("navigation-test")
            .query::<String>(&mut connection)
            .unwrap(),
        "target"
    );
    // A failed switch must not replace the previous destination.
    assert!(matches!(
        connect("unknown"),
        Event::Executed {
            connected: true,
            ..
        }
    ));
    let Event::Connected { config, .. } = connect("-") else {
        panic!("expected previous connection")
    };
    assert_eq!(config.info.addr(), source.config.info.addr());
    assert_eq!(config.info.redis_settings().db(), 0);
    assert_eq!(worker_command(&workers, "PING"), ["PONG"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_navigation_discovers_peers_and_switches_for_administration() {
    // Newer Redis requires an explicit opt-out for a non-TLS cluster bus.
    // Probe the setting so older Redis versions never see an unknown option.
    let probe = RedisFixture::new();
    let bus_protection_supported = !redis::cmd("CONFIG")
        .arg("GET")
        .arg("cluster-bus-port-protected-mode")
        .query::<Vec<String>>(&mut probe.connection())
        .unwrap()
        .is_empty();
    drop(probe);
    let cluster_node = |port: u16, bus: u16| {
        let port = port.to_string();
        let bus = bus.to_string();
        let mut args = vec![
            "--bind",
            "127.0.0.1",
            "--port",
            &port,
            "--cluster-enabled",
            "yes",
            "--cluster-config-file",
            "nodes.conf",
            "--cluster-port",
            &bus,
        ];
        if bus_protection_supported {
            args.extend(["--cluster-bus-port-protected-mode", "no"]);
        }
        RedisFixture::with_args(&args)
    };
    let first_port = unused_tcp_port();
    let first = cluster_node(first_port, unused_tcp_port());
    let second_port = unused_tcp_port();
    let second_bus = unused_tcp_port();
    let second = cluster_node(second_port, second_bus);
    redis::cmd("CLUSTER")
        .arg("MEET")
        .arg("127.0.0.1")
        .arg(second_port)
        .arg(second_bus)
        .query::<()>(&mut first.connection())
        .unwrap();
    let mut config = first.config.clone();
    config.info = ("127.0.0.1", first_port).into_connection_info().unwrap();
    let target =
        crate::navigation::Endpoint::parse(&format!("127.0.0.1:{second_port}"))
            .unwrap();
    let start = Instant::now();
    let peers = loop {
        let peers = crate::navigation::discover(&config);
        if peers.contains(&target) {
            break peers;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let navigation = crate::navigation::Navigation {
        settings: crate::navigation::Settings::default(),
        instances: std::collections::BTreeMap::new(),
        resp: 2,
    };
    let destination = navigation
        .resolve(&["--cluster".into(), target.target()], &config, &peers)
        .unwrap();
    // Navigation discovery is independent of automatic MOVED/ASK following.
    config.cluster = crate::session::ClusterMode::Disabled;
    let session = Session::open(config).await.unwrap();
    assert!(!session.connection.cluster);
    let workers = crate::worker::Workers::start(session);
    assert!(matches!(
        workers.events.recv().unwrap(),
        crate::worker::Event::Connected { .. }
    ));
    workers
        .execution
        .send(crate::worker::Execution::Connect {
            args: vec!["--cluster".into(), target.target()],
            navigation: std::sync::Arc::new(navigation),
        })
        .unwrap();
    let crate::worker::Event::Connected { config, .. } =
        workers.events.recv_timeout(Duration::from_secs(3)).unwrap()
    else {
        panic!("expected peer connection")
    };
    assert_eq!(config.info.addr(), destination.info.addr());
    assert!(
        worker_command(&workers, "CONFIG GET port")
            .join(" ")
            .contains(&second_port.to_string())
    );
    drop(second);
}
