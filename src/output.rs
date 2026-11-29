//! redis-cli output modes. The terminal keeps control bytes escaped.
use std::io::{self, IsTerminal, Write};

use redis::Value;

pub fn error_message(error: &redis::RedisError) -> String {
    if matches!(
        error.kind(),
        redis::ErrorKind::Server(_) | redis::ErrorKind::Extension
    ) && let Some(code) = error.code()
    {
        return server_error_message(code, error.detail()).to_owned();
    }
    error.to_string()
}

pub fn server_error_message<'a>(
    code: &'a str,
    detail: Option<&'a str>,
) -> &'a str {
    detail.filter(|detail| !detail.is_empty()).unwrap_or(code)
}

#[derive(Clone, Debug, Default, clap::Args)]
#[group(id = "OutputOptions", multiple = true)]
// Clap models independent command-line switches as booleans.
#[allow(clippy::struct_excessive_bools)]
pub struct Options {
    /// Write reply bytes verbatim (default when stdout is not a terminal)
    #[arg(long, overrides_with_all = ["no_raw", "csv", "json", "quoted_json"])]
    pub raw: bool,
    /// Force human-readable replies, including when output is redirected
    #[arg(long, overrides_with_all = ["raw", "csv", "json", "quoted_json"])]
    pub no_raw: bool,
    /// Print comma-separated replies with redis-cli string escaping
    #[arg(long, overrides_with_all = ["raw", "no_raw", "json", "quoted_json"])]
    pub csv: bool,
    /// Print JSON replies (selects RESP3 unless -2 is given)
    #[arg(long, overrides_with_all = ["raw", "no_raw", "csv", "quoted_json"])]
    pub json: bool,
    /// Print JSON with ASCII-safe, byte-preserving string escapes
    #[arg(long, overrides_with_all = ["raw", "no_raw", "csv", "json"])]
    pub quoted_json: bool,
    /// Separator between raw array elements (default: newline)
    #[arg(short = 'd', value_name = "DELIMITER")]
    pub delimiter: Option<String>,
    /// Separator between raw replies (default: newline; use -D '' for none)
    #[arg(short = 'D', value_name = "DELIMITER")]
    pub response_delimiter: Option<String>,
}

impl Options {
    pub fn print(&self, reply: &Value) -> io::Result<()> {
        let mut out = io::stdout().lock();
        self.write(&mut out, reply, io::stdout().is_terminal())?;
        out.flush()
    }

    pub fn lines(&self, reply: &Value) -> Vec<String> {
        if let Value::Push { kind, data } = reply {
            if !self.csv
                && !self.json
                && !self.quoted_json
                && *kind == redis::PushKind::Invalidate
                && let Some(lines) = invalidation_lines(data)
            {
                return lines;
            }
            return self.lines(&push_array(kind, data));
        }
        if self.csv || self.json || self.quoted_json {
            let mut bytes = Vec::new();
            self.write(&mut bytes, reply, true)
                .expect("writing to a Vec cannot fail");
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::to_owned)
                .collect()
        } else {
            // Raw control bytes would corrupt the live editor's cursor state.
            format_reply(reply)
        }
    }

    pub fn write(
        &self,
        out: &mut impl Write,
        reply: &Value,
        terminal: bool,
    ) -> io::Result<()> {
        if let Value::Push { kind, data } = reply {
            return self.write(out, &push_array(kind, data), terminal);
        }
        if self.json || self.quoted_json {
            json_reply(out, reply, self.quoted_json)?;
        } else if self.csv {
            csv_reply(out, reply)?;
        } else if self.raw || (!self.no_raw && !terminal) {
            raw_reply(out, reply, self.delimiter.as_deref().unwrap_or("\n"))?;
            return out.write_all(
                self.response_delimiter
                    .as_deref()
                    .unwrap_or("\n")
                    .as_bytes(),
            );
        } else {
            for line in format_reply(reply) {
                writeln!(out, "{line}")?;
            }
            return Ok(());
        }
        writeln!(out)
    }
}

pub fn format_reply(value: &Value) -> Vec<String> {
    match value {
        Value::Nil => vec!["(nil)".into()],
        Value::Okay => vec!["OK".into()],
        Value::Int(n) => vec![format!("(integer) {n}")],
        Value::BulkString(bytes) => vec![crate::input::quote_like(bytes, "\"")],
        Value::SimpleString(s) | Value::VerbatimString { text: s, .. } => {
            vec![crate::input::quote(s.as_bytes())]
        }
        Value::Array(values) | Value::Push { data: values, .. } => {
            format_collection(values.iter().map(format_reply), ')', "array")
        }
        Value::Set(values) => {
            format_collection(values.iter().map(format_reply), '~', "set")
        }
        Value::Map(entries) => format_collection(
            entries.iter().map(|(key, value)| {
                let mut lines = format_reply(key);
                let last = lines.last_mut().expect("replies have a line");
                last.push_str(" => ");
                let mut values = format_reply(value).into_iter();
                if !starts_numbered_sequence(value) {
                    last.push_str(&values.next().expect("replies have a line"));
                }
                lines.extend(values);
                lines
            }),
            '#',
            "hash",
        ),
        Value::Attribute { data, .. } => format_reply(data),
        Value::Double(n) => vec![format!("(double) {n}")],
        Value::Boolean(b) => vec![format!("(boolean) {b}")],
        Value::BigNumber(n) => vec![format!("(big number) {n}")],
        Value::ServerError(error) => vec![format!(
            "(error) {}",
            crate::input::escape_controls(server_error_message(
                error.code(),
                error.details()
            ))
        )],
        _ => vec!["(unsupported Redis reply type)".into()],
    }
}

fn starts_numbered_sequence(value: &Value) -> bool {
    match value {
        Value::Array(values)
        | Value::Set(values)
        | Value::Push { data: values, .. } => !values.is_empty(),
        Value::Attribute { data, .. } => starts_numbered_sequence(data),
        _ => false,
    }
}

fn format_collection(
    entries: impl ExactSizeIterator<Item = Vec<String>>,
    marker: char,
    kind: &str,
) -> Vec<String> {
    if entries.len() == 0 {
        return vec![format!("(empty {kind})")];
    }
    let width = entries.len().to_string().len();
    let indent = " ".repeat(width + 2);
    entries
        .enumerate()
        .flat_map(|(index, lines)| {
            let indent = &indent;
            lines.into_iter().enumerate().map(move |(line, text)| {
                if line == 0 {
                    format!("{:>width$}{marker} {text}", index + 1)
                } else {
                    format!("{indent}{text}")
                }
            })
        })
        .collect()
}

fn invalidation_lines(data: &[Value]) -> Option<Vec<String>> {
    match data {
        [Value::Nil] => Some(vec!["-> invalidate: (nil)".into()]),
        [Value::Array(keys)] => keys
            .iter()
            .map(|key| {
                let bytes = match key {
                    Value::BulkString(bytes) => bytes.as_slice(),
                    Value::SimpleString(text) => text.as_bytes(),
                    _ => return None,
                };
                Some(format!(
                    "-> invalidate: {}",
                    crate::input::quote_like(bytes, "'")
                ))
            })
            .collect(),
        _ => None,
    }
}

fn push_array(kind: &redis::PushKind, data: &[Value]) -> Value {
    let mut values = Vec::with_capacity(data.len() + 1);
    values.push(Value::SimpleString(kind.to_string()));
    values.extend_from_slice(data);
    Value::Array(values)
}

fn raw_reply(
    out: &mut impl Write,
    value: &Value,
    delimiter: &str,
) -> io::Result<()> {
    match value {
        Value::Nil => Ok(()),
        Value::Okay => out.write_all(b"OK"),
        Value::BulkString(bytes) => out.write_all(bytes),
        Value::SimpleString(s) | Value::VerbatimString { text: s, .. } => {
            out.write_all(s.as_bytes())
        }
        Value::Int(n) => write!(out, "{n}"),
        Value::Double(n) => write!(out, "{n}"),
        Value::BigNumber(n) => write!(out, "{n}"),
        Value::Boolean(b) => {
            out.write_all(if *b { b"(true)" } else { b"(false)" })
        }
        Value::Array(values)
        | Value::Set(values)
        | Value::Push { data: values, .. } => {
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.write_all(delimiter.as_bytes())?;
                }
                raw_reply(out, value, delimiter)?;
            }
            Ok(())
        }
        Value::Map(entries) => {
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.write_all(delimiter.as_bytes())?;
                }
                raw_reply(out, key, delimiter)?;
                out.write_all(b" ")?;
                raw_reply(out, value, delimiter)?;
            }
            Ok(())
        }
        Value::Attribute { data, .. } => raw_reply(out, data, delimiter),
        Value::ServerError(error) => out.write_all(
            server_error_message(error.code(), error.details()).as_bytes(),
        ),
        _ => Err(io::Error::other("unsupported Redis reply type")),
    }
}

fn quoted(bytes: &[u8]) -> String {
    crate::input::quote_like(bytes, "\"")
}

fn csv_reply(out: &mut impl Write, value: &Value) -> io::Result<()> {
    match value {
        Value::Nil => out.write_all(b"NULL"),
        Value::Okay => out.write_all(b"\"OK\""),
        Value::BulkString(bytes) => out.write_all(quoted(bytes).as_bytes()),
        Value::SimpleString(s) | Value::VerbatimString { text: s, .. } => {
            out.write_all(quoted(s.as_bytes()).as_bytes())
        }
        Value::Boolean(b) => write!(out, "{b}"),
        Value::Array(values)
        | Value::Set(values)
        | Value::Push { data: values, .. } => {
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                csv_reply(out, value)?;
            }
            Ok(())
        }
        Value::Map(entries) => {
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                csv_reply(out, key)?;
                out.write_all(b",")?;
                csv_reply(out, value)?;
            }
            Ok(())
        }
        Value::Attribute { data, .. } => csv_reply(out, data),
        Value::ServerError(error) => write!(
            out,
            "ERROR,{}",
            quoted(
                server_error_message(error.code(), error.details()).as_bytes()
            )
        ),
        _ => raw_reply(out, value, ","),
    }
}

fn json_string(
    out: &mut impl Write,
    bytes: &[u8],
    ascii: bool,
) -> io::Result<()> {
    if ascii {
        let escaped = quoted(bytes);
        // Quoted JSON represents Redis's byte escapes as literal JSON strings.
        serde_json::to_writer(out, &escaped[1..escaped.len() - 1])?;
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        serde_json::to_writer(out, text)?;
    } else {
        // Invalid UTF-8 must not silently become replacement characters.
        return json_string(out, bytes, true);
    }
    Ok(())
}

fn json_reply(
    out: &mut impl Write,
    value: &Value,
    ascii: bool,
) -> io::Result<()> {
    match value {
        Value::Nil => out.write_all(b"null"),
        Value::Okay => json_string(out, b"OK", ascii),
        Value::BulkString(bytes) => json_string(out, bytes, ascii),
        Value::SimpleString(s) | Value::VerbatimString { text: s, .. } => {
            json_string(out, s.as_bytes(), ascii)
        }
        Value::Boolean(b) => write!(out, "{b}"),
        Value::Double(n) if !n.is_finite() => {
            json_string(out, n.to_string().as_bytes(), ascii)
        }
        Value::Array(values)
        | Value::Set(values)
        | Value::Push { data: values, .. } => {
            out.write_all(b"[")?;
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                json_reply(out, value, ascii)?;
            }
            out.write_all(b"]")
        }
        Value::Map(entries) => {
            out.write_all(b"{")?;
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                match key {
                    Value::BulkString(_)
                    | Value::SimpleString(_)
                    | Value::VerbatimString { .. }
                    | Value::Okay => json_reply(out, key, ascii)?,
                    _ => {
                        let mut bytes = Vec::new();
                        json_reply(&mut bytes, key, ascii)?;
                        json_string(out, &bytes, false)?;
                    }
                }
                out.write_all(b":")?;
                json_reply(out, value, ascii)?;
            }
            out.write_all(b"}")
        }
        Value::Attribute { data, .. } => json_reply(out, data, ascii),
        Value::ServerError(error) => {
            out.write_all(b"{\"error\":")?;
            json_string(
                out,
                server_error_message(error.code(), error.details()).as_bytes(),
                ascii,
            )?;
            out.write_all(b"}")
        }
        _ => raw_reply(out, value, ","),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_strings_are_always_quoted_in_formatted_output() {
        for (bytes, expected) in [
            (b"bar".as_slice(), r#""bar""#),
            (b"", r#""""#),
            (b"hello world", r#""hello world""#),
            (b"a\"b\\c", r#""a\"b\\c""#),
            (b"\n\r\t\0\x1b\xff", r#""\n\r\t\x00\x1b\xff""#),
        ] {
            let reply = Value::BulkString(bytes.to_vec());
            assert_eq!(Options::default().lines(&reply), [expected]);
            assert_eq!(
                Options::default().lines(&Value::Array(vec![reply.clone()])),
                [format!("1) {expected}")]
            );
            for (options, terminal) in [
                (Options::default(), true),
                (
                    Options {
                        no_raw: true,
                        ..Options::default()
                    },
                    false,
                ),
            ] {
                let mut output = Vec::new();
                options.write(&mut output, &reply, terminal).unwrap();
                assert_eq!(output, format!("{expected}\n").as_bytes());
            }
            let mut raw = Vec::new();
            Options::default().write(&mut raw, &reply, false).unwrap();
            assert_eq!(raw, [bytes, b"\n"].concat());
        }
        for (reply, expected) in [
            (Value::Okay, "OK"),
            (Value::SimpleString("PONG".into()), "PONG"),
            (Value::SimpleString("QUEUED".into()), "QUEUED"),
        ] {
            assert_eq!(Options::default().lines(&reply), [expected]);
        }
    }

    #[test]
    fn server_errors_show_messages_or_codes_in_every_format() {
        for (wire, message) in [
            ("-ERR syntax error\r\n", "syntax error"),
            ("-WRONGTYPE wrong kind of value\r\n", "wrong kind of value"),
            ("-ERR\r\n", "ERR"),
            ("-CUSTOM\r\n", "CUSTOM"),
        ] {
            let value = redis::parse_redis_value(wire.as_bytes()).unwrap();
            let Value::ServerError(error) = &value else {
                panic!("expected server error");
            };
            assert_eq!(
                error_message(&redis::RedisError::from(error.clone())),
                message
            );
            assert_eq!(
                Options::default().lines(&Value::Array(vec![value.clone()])),
                [format!("1) (error) {message}")]
            );
            for options in [
                Options {
                    raw: true,
                    ..Options::default()
                },
                Options {
                    csv: true,
                    ..Options::default()
                },
                Options {
                    json: true,
                    ..Options::default()
                },
                Options {
                    quoted_json: true,
                    ..Options::default()
                },
            ] {
                let mut bytes = Vec::new();
                options.write(&mut bytes, &value, false).unwrap();
                let expected = if options.csv {
                    format!("ERROR,\"{message}\"\n")
                } else if options.json || options.quoted_json {
                    format!("{{\"error\":\"{message}\"}}\n")
                } else {
                    format!("{message}\n")
                };
                assert_eq!(bytes, expected.as_bytes());
            }
        }
        let value = redis::parse_redis_value(b"-ERR bad\x1b[31m\r\n").unwrap();
        assert_eq!(
            Options::default().lines(&value),
            [r"(error) bad\u{1b}[31m"]
        );
    }

    #[test]
    fn client_and_connection_errors_keep_their_context() {
        for error in [
            redis::RedisError::from((
                redis::ErrorKind::UnexpectedReturnType,
                "unexpected reply",
                "expected an integer".to_owned(),
            )),
            redis::RedisError::from((
                redis::ErrorKind::Client,
                "invalid cluster redirect address",
            )),
            redis::RedisError::from(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "connection reset by peer",
            )),
        ] {
            assert_eq!(error_message(&error), error.to_string());
        }
    }

    #[test]
    fn invalidations_show_each_key_or_nil() {
        let options = Options::default();
        for (keys, expected) in [
            (Value::Nil, vec!["-> invalidate: (nil)"]),
            (Value::Array(vec![]), vec![]),
            (
                Value::Array(vec![Value::BulkString(b"foo".to_vec())]),
                vec!["-> invalidate: 'foo'"],
            ),
            (
                Value::Array(vec![
                    Value::BulkString(b"foo".to_vec()),
                    Value::BulkString(b"a'b\\c".to_vec()),
                    Value::BulkString(vec![]),
                    Value::BulkString(b"\x1b\n\xff".to_vec()),
                ]),
                vec![
                    "-> invalidate: 'foo'",
                    "-> invalidate: 'a\\'b\\\\c'",
                    "-> invalidate: ''",
                    "-> invalidate: \"\\x1b\\n\\xff\"",
                ],
            ),
        ] {
            let push = Value::Push {
                kind: redis::PushKind::Invalidate,
                data: vec![keys],
            };
            assert_eq!(options.lines(&push), expected);
        }
    }

    #[test]
    fn other_pushes_and_unexpected_invalidations_keep_generic_formatting() {
        for (kind, data) in [
            (redis::PushKind::Invalidate, vec![Value::Int(1)]),
            (
                redis::PushKind::Invalidate,
                vec![Value::Array(vec![
                    Value::BulkString(b"foo".to_vec()),
                    Value::Int(1),
                ])],
            ),
            (
                redis::PushKind::Message,
                vec![Value::SimpleString("hello".into())],
            ),
        ] {
            let expected = Options::default().lines(&push_array(&kind, &data));
            assert_eq!(
                Options::default().lines(&Value::Push { kind, data }),
                expected
            );
        }
    }

    #[test]
    fn invalidation_structured_and_noninteractive_output_is_unchanged() {
        let push = Value::Push {
            kind: redis::PushKind::Invalidate,
            data: vec![Value::Array(vec![Value::BulkString(b"foo".to_vec())])],
        };
        for (options, expected) in [
            (
                Options {
                    json: true,
                    ..Options::default()
                },
                "[\"invalidate\",[\"foo\"]]",
            ),
            (
                Options {
                    quoted_json: true,
                    ..Options::default()
                },
                "[\"invalidate\",[\"foo\"]]",
            ),
            (
                Options {
                    csv: true,
                    ..Options::default()
                },
                "\"invalidate\",\"foo\"",
            ),
        ] {
            assert_eq!(options.lines(&push), vec![expected]);
        }
        let mut bytes = Vec::new();
        Options::default().write(&mut bytes, &push, false).unwrap();
        assert_eq!(bytes, b"invalidate\nfoo\n");
    }

    #[test]
    fn raw_delimiters_preserve_bytes_and_empty_values() {
        let options = Options {
            delimiter: Some("|".into()),
            response_delimiter: Some(String::new()),
            ..Options::default()
        };
        let mut bytes = Vec::new();
        options
            .write(
                &mut bytes,
                &Value::Array(vec![
                    Value::BulkString(vec![0, 255]),
                    Value::Nil,
                    Value::Int(42),
                ]),
                false,
            )
            .unwrap();
        assert_eq!(bytes, b"\0\xff||42");
        bytes.clear();
        options
            .write(
                &mut bytes,
                &Value::Map(vec![(Value::Int(1), Value::Int(2))]),
                false,
            )
            .unwrap();
        assert_eq!(bytes, b"1 2");
    }

    #[test]
    fn raw_maps_preserve_nested_bulk_bytes_and_delimiters() {
        let reply = Value::Map(vec![(
            Value::BulkString(b"k\0\xff".to_vec()),
            Value::Attribute {
                data: Box::new(Value::Array(vec![
                    Value::BulkString(b"\"v\"\n\x1b".to_vec()),
                    Value::BulkString(vec![]),
                ])),
                attributes: vec![],
            },
        )]);
        for options in [
            Options::default(),
            Options {
                raw: true,
                ..Options::default()
            },
        ] {
            let mut bytes = Vec::new();
            options.write(&mut bytes, &reply, false).unwrap();
            assert_eq!(bytes, b"k\0\xff \"v\"\n\x1b\n\n");
        }
    }

    #[test]
    fn structured_formats_handle_resp3_and_binary_strings() {
        let value = Value::Map(vec![(
            Value::Int(1),
            Value::Set(vec![
                Value::Boolean(true),
                Value::Nil,
                Value::BulkString(vec![255]),
            ]),
        )]);
        let mut bytes = Vec::new();
        Options {
            json: true,
            ..Options::default()
        }
        .write(&mut bytes, &value, false)
        .unwrap();
        let decoded: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded["1"], serde_json::json!([true, null, "\\xff"]));
        bytes.clear();
        Options {
            csv: true,
            ..Options::default()
        }
        .write(&mut bytes, &value, false)
        .unwrap();
        assert_eq!(bytes, b"1,true,NULL,\"\\xff\"\n");
    }

    fn bulk(text: &str) -> Value {
        Value::BulkString(text.as_bytes().to_vec())
    }

    #[test]
    fn wide_indexes_align_nested_lines() {
        let mut values = vec![Value::Nil; 9];
        values.push(Value::Array(vec![Value::Int(1), Value::Int(2)]));
        let lines = format_reply(&Value::Array(values));
        assert_eq!(lines[9], "10) 1) (integer) 1");
        assert_eq!(lines[10], "    2) (integer) 2");
    }

    #[test]
    fn bulk_replies_are_always_quoted_and_binary_safe() {
        assert_eq!(format_reply(&bulk("bar")), [r#""bar""#]);
        assert_eq!(format_reply(&bulk("")), [r#""""#]);
        assert_eq!(
            format_reply(&Value::BulkString(
                b"a\"\\\n\r\t\0\x1b\x7f\xff".to_vec()
            )),
            [r#""a\"\\\n\r\t\x00\x1b\x7f\xff""#]
        );
        assert_eq!(format_reply(&bulk("é")), [r#""\xc3\xa9""#]);
        assert_eq!(format_reply(&Value::Okay), ["OK"]);
        assert_eq!(
            format_reply(&Value::SimpleString("QUEUED".into())),
            ["QUEUED"]
        );
    }

    #[test]
    fn maps_number_key_value_pairs() {
        let map = Value::Map(vec![
            (bulk("k1"), bulk("v1")),
            (bulk("k2"), bulk("v2")),
            (bulk("k3"), bulk("v3")),
        ]);
        assert_eq!(
            format_reply(&map),
            [
                r#"1# "k1" => "v1""#,
                r#"2# "k2" => "v2""#,
                r#"3# "k3" => "v3""#,
            ]
        );
    }

    #[test]
    fn empty_collections_and_sets_identify_their_types() {
        assert_eq!(format_reply(&Value::Map(vec![])), ["(empty hash)"]);
        assert_eq!(format_reply(&Value::Set(vec![])), ["(empty set)"]);
        assert_eq!(format_reply(&Value::Array(vec![])), ["(empty array)"]);
        assert_eq!(
            format_reply(&Value::Set(vec![bulk("a"), bulk("b")])),
            [r#"1~ "a""#, r#"2~ "b""#]
        );
    }

    #[test]
    fn nested_maps_and_sequences_preserve_structure() {
        let map = Value::Map(vec![
            (bulk("a"), Value::Array(vec![bulk("x"), bulk("y")])),
            (bulk("b"), Value::Map(vec![(bulk("k"), bulk("v"))])),
            (Value::Array(vec![Value::Int(1), Value::Int(2)]), Value::Nil),
            (bulk("empty"), Value::Map(vec![])),
        ]);
        assert_eq!(
            format_reply(&Value::Array(vec![map, bulk("tail")])),
            [
                r#"1) 1# "a" => "#,
                r#"      1) "x""#,
                r#"      2) "y""#,
                r#"   2# "b" => 1# "k" => "v""#,
                "   3# 1) (integer) 1",
                "      2) (integer) 2 => (nil)",
                r#"   4# "empty" => (empty hash)"#,
                r#"2) "tail""#,
            ]
        );
    }

    #[test]
    fn collection_numbering_aligns_nested_lines_after_nine_entries() {
        let map = Value::Map(
            (1..=10)
                .map(|n| {
                    (Value::Int(n), Value::Array(vec![bulk("a"), bulk("b")]))
                })
                .collect(),
        );
        let lines = format_reply(&map);
        assert_eq!(lines[0], " 1# (integer) 1 => ");
        assert_eq!(lines[1], r#"    1) "a""#);
        assert_eq!(lines[27], "10# (integer) 10 => ");
        assert_eq!(lines[29], r#"    2) "b""#);
    }
}
