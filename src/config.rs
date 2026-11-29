//! User settings, separate from the active Redis session's connection state.
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crossterm::style::Color;
use serde::{Deserialize, Deserializer, de::Error};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[allow(clippy::struct_excessive_bools)] // Independent user toggles, not states.
pub struct Settings {
    pub resp: u8,
    pub auto_cluster: bool,
    pub history_per_server: bool,
    #[serde(deserialize_with = "alternate_prefix")]
    pub alternate_prefix: char,
    pub safe_reads: crate::safe_read::Settings,
    pub size_hints: bool,
    pub size_hint_threshold: u64,
    pub tick_ms: u64,
    pub size_hint_refresh_ms: i64,
    pub scan_hint_refresh_ms: i64,
    pub keys_hints: KeysHints,
    pub prompt: crate::prompt::Prompt,
    pub encrypt_auth: bool,
    pub save_auth: crate::auth::SaveAuth,
    pub theme: Theme,
    pub instances: BTreeMap<String, Instance>,
    pub navigation: crate::navigation::Settings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            resp: 2,
            auto_cluster: true,
            history_per_server: true,
            alternate_prefix: 'x',
            safe_reads: crate::safe_read::Settings::default(),
            size_hints: true,
            size_hint_threshold: 10_000,
            tick_ms: 100,
            size_hint_refresh_ms: 500,
            scan_hint_refresh_ms: 5000,
            keys_hints: KeysHints::default(),
            prompt: crate::prompt::Prompt::default(),
            encrypt_auth: false,
            save_auth: crate::auth::SaveAuth::default(),
            theme: Theme::default(),
            instances: BTreeMap::new(),
            navigation: crate::navigation::Settings::default(),
        }
    }
}

fn alternate_prefix<'de, D>(deserializer: D) -> Result<char, D::Error>
where
    D: Deserializer<'de>,
{
    let binding = String::deserialize(deserializer)?.to_ascii_lowercase();
    let letter = binding.strip_prefix("ctrl+").unwrap_or_default();
    if letter.len() != 1 || !letter.as_bytes()[0].is_ascii_lowercase() {
        return Err(D::Error::custom(
            "alternate-prefix must be Ctrl+<letter> (a-z)",
        ));
    }
    let letter = char::from(letter.as_bytes()[0]);
    if "acdehijklmru".contains(letter) {
        return Err(D::Error::custom(
            "alternate-prefix conflicts with an editor shortcut or terminal key",
        ));
    }
    Ok(letter)
}

/// A refresh interval in milliseconds; zero or negative disables refreshing.
pub fn refresh_interval(ms: i64) -> Option<std::time::Duration> {
    u64::try_from(ms)
        .ok()
        .filter(|&ms| ms > 0)
        .map(std::time::Duration::from_millis)
}

impl Settings {
    pub fn load(path: Option<&Path>, disabled: bool) -> io::Result<Self> {
        if disabled {
            return Ok(Self::default());
        }
        Self::find(path)?
            .map_or_else(|| Ok(Self::default()), |path| Self::read(&path))
    }

    pub fn find(path: Option<&Path>) -> io::Result<Option<PathBuf>> {
        if let Some(path) = path {
            return Ok(Some(path.to_owned()));
        }
        let dirs = xdg::BaseDirectories::new();
        let paths = dirs
            .get_config_home()
            .into_iter()
            .chain(dirs.get_config_dirs())
            .map(|dir| dir.join("rmycli.toml"));
        for path in paths {
            match std::fs::metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => return Ok(Some(path)),
            }
        }
        Ok(None)
    }

    fn read(path: &Path) -> io::Result<Self> {
        let source = std::fs::read_to_string(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot read config {}: {error}", path.display()),
            )
        })?;
        Self::parse(&source).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid config {}: {error}", path.display()),
            )
        })
    }

    pub fn parse(source: &str) -> Result<Self, String> {
        // Do not print the source excerpt: it may contain credentials.
        let settings: Self = toml::from_str(source)
            .map_err(|error: toml::de::Error| error.message().to_owned())?;
        validate_resp(settings.resp)?;
        settings.safe_reads.validate()?;
        if !settings.navigation.shortcut.is_ascii_lowercase() {
            return Err(
                "navigation.shortcut must be a lowercase letter (a-z)".into()
            );
        }
        if settings.navigation.shortcut == 's' {
            return Err(
                "navigation.shortcut 's' is reserved for safe mode".into()
            );
        }
        if settings.navigation.migrate_timeout_ms == 0 {
            return Err("navigation.migrate-timeout-ms must be positive".into());
        }
        if settings.tick_ms == 0 || settings.keys_hints.tick_ms == Some(0) {
            return Err("tick-ms must be a positive integer".into());
        }
        if settings.keys_hints.count == 0 {
            return Err("keys-hints.count must be a positive integer".into());
        }
        for (name, instance) in &settings.instances {
            if name.trim().is_empty() {
                return Err("instance names must not be empty".into());
            }
            instance
                .validate()
                .map_err(|error| format!("instance {name:?}: {error}"))?;
        }
        Ok(settings)
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct KeysHints {
    pub enabled: bool,
    pub count: u64,
    pub tick_ms: Option<u64>,
}

impl Default for KeysHints {
    fn default() -> Self {
        Self {
            enabled: true,
            count: 1000,
            tick_ms: None,
        }
    }
}

const fn validate_resp(version: u8) -> Result<(), &'static str> {
    if matches!(version, 2 | 3) {
        Ok(())
    } else {
        Err("resp must be 2 or 3")
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Theme {
    pub inline_hint: Color,
    pub size_hint: Color,
    pub size_hint_warning: Color,
    #[serde(deserialize_with = "command_colors")]
    pub commands: BTreeMap<String, Color>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            inline_hint: Color::DarkGrey,
            size_hint: Color::DarkCyan,
            size_hint_warning: Color::Red,
            commands: BTreeMap::new(),
        }
    }
}

impl Theme {
    /// The caller supplies the canonical command name from server metadata.
    pub fn hint_color(&self, command: &str) -> Color {
        let mut name = command;
        loop {
            if let Some(color) = self.commands.get(name) {
                return *color;
            }
            let Some((parent, _)) = name.rsplit_once(' ') else {
                return self.inline_hint;
            };
            name = parent;
        }
    }
}

fn command_colors<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Color>, D::Error>
where
    D: Deserializer<'de>,
{
    let colors = BTreeMap::<String, Color>::deserialize(deserializer)?;
    let mut normalized = BTreeMap::new();
    for (name, color) in colors {
        let name = normalize_command(&name);
        if name.is_empty() {
            return Err(D::Error::custom("command names must not be empty"));
        }
        if normalized.insert(name.clone(), color).is_some() {
            return Err(D::Error::custom(format!(
                "duplicate command color for {name:?}"
            )));
        }
    }
    Ok(normalized)
}

pub fn normalize_command(name: &str) -> String {
    name.split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Instance {
    pub resp: Option<u8>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub db: Option<i64>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub password_env: Option<String>,
    pub tls: bool,
}

impl Instance {
    fn validate(&self) -> Result<(), &'static str> {
        if let Some(resp) = self.resp {
            validate_resp(resp)?;
        }
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.trim().is_empty())
        {
            return Err("host must not be empty");
        }
        if self.port == Some(0) {
            return Err("port must be between 1 and 65535");
        }
        if self.db.is_some_and(|db| db < 0) {
            return Err("db must be nonnegative");
        }
        if self.password.is_some() && self.password_env.is_some() {
            return Err("use either password or password-env, not both");
        }
        if self
            .password_env
            .as_ref()
            .is_some_and(|name| name.is_empty() || name.contains(['=', '\0']))
        {
            return Err(
                "password-env must be a valid environment variable name",
            );
        }
        Ok(())
    }

    pub fn password(
        &self,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Option<String>, String> {
        self.password_env.as_ref().map_or_else(
            || Ok(self.password.clone()),
            |name| {
                lookup(name).map(Some).ok_or_else(|| {
                    format!("password environment variable {name:?} is not set or is not Unicode")
                })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_uses_the_builtin_prompt() {
        let settings =
            Settings::parse(include_str!("../rmycli.dist.toml")).unwrap();
        assert_eq!(settings.prompt.source(), crate::prompt::DEFAULT);
        assert_eq!(settings.alternate_prefix, 'x');
    }

    #[test]
    fn alternate_prefix_validates_control_letters() {
        assert_eq!(Settings::default().alternate_prefix, 'x');
        for binding in ["ctrl+x", "Ctrl+X", "CTRL+G"] {
            let settings =
                Settings::parse(&format!("alternate-prefix = '{binding}'"))
                    .unwrap();
            assert_eq!(
                settings.alternate_prefix,
                binding.chars().last().unwrap().to_ascii_lowercase()
            );
        }
        for binding in
            ["", "x", "alt+x", "ctrl+", "ctrl+xx", "ctrl+é", "ctrl+["]
        {
            assert!(
                Settings::parse(&format!("alternate-prefix = '{binding}'"))
                    .is_err()
            );
        }
        for letter in "acdehijklmru".chars() {
            assert!(
                Settings::parse(&format!("alternate-prefix = 'ctrl+{letter}'"))
                    .is_err()
            );
        }
        assert!(Settings::parse("alternate-prefix = 24").is_err());
    }

    #[test]
    fn defaults_and_partial_settings() {
        let settings = Settings::parse("").unwrap();
        assert_eq!(settings.resp, 2);
        assert_eq!(Settings::parse("resp = 2").unwrap().resp, 2);
        assert_eq!(Settings::parse("resp = 3").unwrap().resp, 3);
        assert!(!settings.encrypt_auth);
        assert!(Settings::parse("encrypt-auth = true").unwrap().encrypt_auth);
        assert!(settings.auto_cluster);
        assert!(settings.history_per_server);
        assert!(
            !Settings::parse("history-per-server = false")
                .unwrap()
                .history_per_server
        );
        assert!(
            !Settings::parse("auto-cluster = false")
                .unwrap()
                .auto_cluster
        );
        assert_eq!(settings.theme.hint_color("GET"), Color::DarkGrey);
        assert!(settings.instances.is_empty());
        let settings =
            Settings::parse("[theme]\ninline-hint = '#12abEF'").unwrap();
        assert_eq!(
            settings.theme.hint_color("GET"),
            Color::Rgb {
                r: 18,
                g: 171,
                b: 239
            }
        );
    }

    #[test]
    fn command_colors_are_normalized_and_inherit_from_parent() {
        let settings = Settings::parse(
            "[theme.commands]\nget = 'cyan'\nxgroup = 'green'\n\
             ' xgroup   create ' = 'red'",
        )
        .unwrap();
        assert_eq!(settings.theme.hint_color("GET"), Color::Cyan);
        assert_eq!(settings.theme.hint_color("XGROUP CREATE"), Color::Red);
        assert_eq!(settings.theme.hint_color("XGROUP DESTROY"), Color::Green);
        assert_eq!(settings.theme.hint_color("GETEX"), Color::DarkGrey);
    }

    #[test]
    fn size_hint_defaults_and_overrides() {
        for source in ["", include_str!("../rmycli.dist.toml")] {
            let settings = Settings::parse(source).unwrap();
            assert!(settings.size_hints);
            assert_eq!(settings.size_hint_threshold, 10_000);
            assert_eq!(settings.tick_ms, 100);
            assert_eq!(settings.size_hint_refresh_ms, 500);
            assert_eq!(settings.scan_hint_refresh_ms, 5000);
            assert!(settings.keys_hints.enabled);
            assert_eq!(settings.keys_hints.count, 1000);
            assert_eq!(settings.keys_hints.tick_ms, None);
            assert_eq!(settings.theme.size_hint, Color::DarkCyan);
            assert_eq!(settings.theme.size_hint_warning, Color::Red);
        }
        let settings = Settings::parse(
            "size-hints = false\nsize-hint-threshold = 0\n\
             [theme]\nsize-hint = '#123456'\n\
             size-hint-warning = 'ansi_(123)'",
        )
        .unwrap();
        assert!(!settings.size_hints);
        assert_eq!(settings.size_hint_threshold, 0);
        assert_eq!(
            settings.theme.size_hint,
            Color::Rgb {
                r: 18,
                g: 52,
                b: 86
            }
        );
        assert_eq!(settings.theme.size_hint_warning, Color::AnsiValue(123));
    }

    #[test]
    fn refresh_intervals_accept_never_and_milliseconds() {
        let settings = Settings::parse(
            "size-hint-refresh-ms = 0\nscan-hint-refresh-ms = -1",
        )
        .unwrap();
        assert_eq!(refresh_interval(settings.size_hint_refresh_ms), None);
        assert_eq!(refresh_interval(settings.scan_hint_refresh_ms), None);
        let settings = Settings::parse(
            "size-hint-refresh-ms = 250\nscan-hint-refresh-ms = 60000",
        )
        .unwrap();
        assert_eq!(
            refresh_interval(settings.size_hint_refresh_ms),
            Some(std::time::Duration::from_millis(250))
        );
        assert_eq!(
            refresh_interval(settings.scan_hint_refresh_ms),
            Some(std::time::Duration::from_secs(60))
        );
        assert_eq!(refresh_interval(i64::MIN), None);
        assert!(Settings::parse("size-hint-refresh-ms = '500'").is_err());
        assert!(Settings::parse("scan-hint-refresh-ms = 1.5").is_err());
    }

    #[test]
    fn keys_hint_settings_override_independently() {
        let settings = Settings::parse(
            "tick-ms = 250\n[keys-hints]\nenabled = false\ncount = 500\ntick-ms = 20",
        ).unwrap();
        assert_eq!(settings.tick_ms, 250);
        assert!(!settings.keys_hints.enabled);
        assert_eq!(settings.keys_hints.count, 500);
        assert_eq!(settings.keys_hints.tick_ms, Some(20));
    }

    #[test]
    fn invalid_settings_are_rejected() {
        for source in [
            "unknown = true",
            "resp3 = true",
            "[instances.qa]\nresp3 = false",
            "encrypt-auth = 'yes'",
            "auto-cluster = 'false'",
            "auto-cluster = 1",
            "history-per-server = 'false'",
            "history-per-server = 1",
            "size-hints = 'false'",
            "size-hints = 1",
            "size-hint-threshold = -1",
            "size-hint-threshold = 1.5",
            "size-hint-threshold = '100'",
            "tick-ms = 0",
            "tick-ms = -1",
            "tick-ms = 1.5",
            "[keys-hints]\nenabled = 'yes'",
            "[keys-hints]\ncount = 0",
            "[keys-hints]\ncount = -1",
            "[keys-hints]\ncount = 1.5",
            "[keys-hints]\ntick-ms = 0",
            "[keys-hints]\ntick-ms = -1",
            "[keys-hints]\ntick-ms = 1.5",
            "[keys-hints]\ntik-ms = 10",
            "[theme]\nsize-hint = 'invisible'",
            "[theme]\nsize-hint-warning = '#12345g'",
            "[theme]\ninline-hnit = 'red'",
            "[theme]\ninline-hint = 'invisible'",
            "[theme]\ninline-hint = '#12345g'",
            "[theme]\ninline-hint = 12",
            "[theme.commands]\nget = 'red'\nGET = 'blue'",
            "[theme.commands]\n' ' = 'red'",
            "[instances.qa]\nport = 0",
            "[instances.qa]\nport = 65536",
            "[instances.qa]\ndb = -1",
            "[instances.qa]\nhost = ''",
            "[instances.qa]\npassword = 'secret'\npassword-env = 'QA_AUTH'",
            "[instances.qa]\npassword-env = ''",
            "[instances.qa]\npassword-env = 'A=B'",
            "[instances.qa]\nusername = 'alice'",
            "[instances.'']",
            "[broken",
        ] {
            assert!(Settings::parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn protocol_versions_require_supported_integers() {
        for prefix in ["", "[instances.qa]\n"] {
            for value in [
                "true", "false", "'2'", "'3'", "2.0", "-1", "0", "1", "4",
                "256",
            ] {
                let source = format!("{prefix}resp = {value}");
                assert!(Settings::parse(&source).is_err(), "{source}");
            }
            let error =
                Settings::parse(&format!("{prefix}resp = 4")).err().unwrap();
            assert!(error.contains("resp must be 2 or 3"), "{error}");
        }
    }

    #[test]
    fn passwords_are_resolved_only_when_requested() {
        let settings = Settings::parse(
            "[instances.qa]\nhost = 'qa.example'\nport = 6380\n\
             user = 'alice'\npassword-env = 'QA_AUTH'\ntls = true\n\
             [instances.local]\npassword = 'local-secret'",
        )
        .unwrap();
        let qa = &settings.instances["qa"];
        assert!(qa.password(|_| None).is_err());
        assert_eq!(
            qa.password(|name| {
                assert_eq!(name, "QA_AUTH");
                Some("env-secret".into())
            })
            .unwrap()
            .as_deref(),
            Some("env-secret")
        );
        assert_eq!(
            settings.instances["local"]
                .password(|_| None)
                .unwrap()
                .as_deref(),
            Some("local-secret")
        );
    }
}
