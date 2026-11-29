//! Named prompt interpolation; styles stay separate from printable text.
use std::fmt::Write as _;
use std::ops::Range;

use crossterm::style::Color;
use redis::{ConnectionAddr, ConnectionInfo};
use serde::Deserialize;

pub const DEFAULT: &str = "{color:cyan}{user}@{address}{database}{reset} {color:green}{ctrl}❯{reset} ";

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct Prompt {
    source: String,
    parts: Vec<Part>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    User,
    Address,
    Host,
    Port,
    Db,
    Database,
    Transport,
    Ctrl,
}

enum Part {
    Text(String),
    Field(Field),
    Color(Color),
}

#[derive(Default)]
pub struct Rendered {
    pub text: String,
    pub styles: Vec<(Range<usize>, Color, bool)>,
}

impl Default for Prompt {
    fn default() -> Self {
        Self::try_from(DEFAULT.to_owned()).expect("valid built-in prompt")
    }
}

impl TryFrom<String> for Prompt {
    type Error = String;

    fn try_from(source: String) -> Result<Self, Self::Error> {
        if source.chars().any(char::is_control) {
            return Err(
                "prompt must be a single line without control characters"
                    .into(),
            );
        }
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut chars = source.chars().peekable();
        while let Some(c) = chars.next() {
            if matches!(c, '{' | '}') && chars.peek() == Some(&c) {
                chars.next();
                literal.push(c);
            } else if c == '{' {
                if !literal.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut literal)));
                }
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => name.push(c),
                        None => {
                            return Err("unclosed prompt placeholder".into());
                        }
                    }
                }
                parts.push(match name.as_str() {
                    "user" => Part::Field(Field::User),
                    "address" => Part::Field(Field::Address),
                    "host" => Part::Field(Field::Host),
                    "port" => Part::Field(Field::Port),
                    "db" => Part::Field(Field::Db),
                    "database" => Part::Field(Field::Database),
                    "transport" => Part::Field(Field::Transport),
                    "ctrl" => Part::Field(Field::Ctrl),
                    "reset" => Part::Color(Color::Reset),
                    _ => {
                        let color = name
                            .strip_prefix("color:")
                            .ok_or("unknown prompt placeholder")?;
                        let color = Color::deserialize(
                            serde::de::value::StrDeserializer::<
                                serde::de::value::Error,
                            >::new(color),
                        )
                        .map_err(|_| "invalid prompt color")?;
                        Part::Color(color)
                    }
                });
            } else if c == '}' {
                return Err(
                    "unmatched prompt brace; use }} for a literal }".into()
                );
            } else {
                literal.push(c);
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Text(literal));
        }
        Ok(Self { source, parts })
    }
}

impl Prompt {
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn render(
        &self,
        info: &ConnectionInfo,
        indicator: &str,
        italic_indicator: bool,
    ) -> Rendered {
        let mut rendered = Rendered::default();
        let mut color = Color::Reset;
        for part in &self.parts {
            let start = rendered.text.len();
            match part {
                Part::Color(next) => {
                    color = *next;
                    continue;
                }
                // Static template text was already checked for control chars.
                Part::Text(text) => rendered.text.push_str(text),
                // Connection values are data, never template syntax or ANSI.
                Part::Field(field) => {
                    append_field(&mut rendered.text, *field, info, indicator);
                }
            }
            let end = rendered.text.len();
            let italic =
                italic_indicator && matches!(part, Part::Field(Field::Ctrl));
            if start != end {
                if let Some((range, previous, previous_italic)) =
                    rendered.styles.last_mut()
                    && *previous == color
                    && *previous_italic == italic
                {
                    range.end = end;
                } else {
                    rendered.styles.push((start..end, color, italic));
                }
            }
        }
        rendered
    }
}

fn append_field(
    out: &mut String,
    field: Field,
    info: &ConnectionInfo,
    indicator: &str,
) {
    let settings = info.redis_settings();
    match field {
        Field::User => crate::input::append_escaped_controls(
            out,
            settings.username().unwrap_or("default"),
        ),
        Field::Address => {
            crate::input::append_escaped_controls(
                out,
                &info.addr().to_string(),
            );
        }
        Field::Host => match info.addr() {
            ConnectionAddr::Tcp(host, _)
            | ConnectionAddr::TcpTls { host, .. } => {
                crate::input::append_escaped_controls(out, host);
            }
            _ => crate::input::append_escaped_controls(
                out,
                &info.addr().to_string(),
            ),
        },
        Field::Port => {
            if let ConnectionAddr::Tcp(_, port)
            | ConnectionAddr::TcpTls { port, .. } = info.addr()
            {
                let _ = write!(out, "{port}");
            }
        }
        Field::Db => {
            let _ = write!(out, "{}", settings.db());
        }
        Field::Database => {
            if settings.db() != 0 {
                let _ = write!(out, "[{}]", settings.db());
            }
        }
        Field::Transport => out.push_str(match info.addr() {
            ConnectionAddr::Tcp(..) => "redis",
            ConnectionAddr::TcpTls { .. } => "rediss",
            ConnectionAddr::Unix(_) => "unix",
            _ => "unknown",
        }),
        Field::Ctrl => crate::input::append_escaped_controls(out, indicator),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::IntoConnectionInfo;

    #[test]
    fn fields_follow_connection_state_without_credentials_or_recursion() {
        let prompt = Prompt::try_from(
            "{{{user}}} {transport} {address} {host} {port} {db}{database}{ctrl}".to_owned(),
        ).unwrap();
        let info = "rediss://alice:secret@localhost:6380/2"
            .into_connection_info()
            .unwrap();
        assert_eq!(
            prompt.render(&info, "[Ctrl]", false).text,
            "{alice} rediss localhost:6380 localhost 6380 2[2][Ctrl]"
        );
        let info = info.set_redis_settings(
            redis::RedisConnectionInfo::default().set_username("{db}\x1b[2J"),
        );
        assert_eq!(
            prompt.render(&info, "", false).text,
            "{{db}\\u{1b}[2J} rediss localhost:6380 localhost 6380 0"
        );
        let socket = ConnectionAddr::Unix("/tmp/redis.sock".into())
            .into_connection_info()
            .unwrap();
        assert_eq!(
            prompt.render(&socket, "", false).text,
            "{default} unix /tmp/redis.sock /tmp/redis.sock  0"
        );
    }

    #[test]
    fn colors_are_separate_from_unicode_text_and_support_theme_formats() {
        let info = "redis://localhost".into_connection_info().unwrap();
        let rendered = Prompt::try_from(
            "{color:#12abef}你{color:ansi_(117)}❯{reset} ".to_owned(),
        )
        .unwrap()
        .render(&info, "", false);
        assert_eq!(rendered.text, "你❯ ");
        assert_eq!(
            rendered.styles,
            vec![
                (
                    0..3,
                    Color::Rgb {
                        r: 18,
                        g: 171,
                        b: 239
                    },
                    false
                ),
                (3..6, Color::AnsiValue(117), false),
                (6..7, Color::Reset, false),
            ]
        );
        assert_eq!(
            Prompt::default().render(&info, "", false).text,
            "default@localhost:6379 ❯ "
        );
    }

    #[test]
    fn invalid_templates_fail_but_empty_and_literal_braces_work() {
        for source in [
            "{",
            "}",
            "{}",
            "{password}",
            "{user",
            "{color:bogus}",
            "{color:#12345g}",
            "a\nb",
            "\x1b[31m",
        ] {
            assert!(Prompt::try_from(source.to_owned()).is_err(), "{source:?}");
        }
        let info = "redis://localhost".into_connection_info().unwrap();
        for (source, expected) in [("", ""), ("{{user}}", "{user}"), ("❯", "❯")]
        {
            assert_eq!(
                Prompt::try_from(source.to_owned())
                    .unwrap()
                    .render(&info, "[Ctrl]", false)
                    .text,
                expected
            );
        }
    }
}
