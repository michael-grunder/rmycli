//! Local connection navigation and endpoint hints, separate from Redis grammar.
use std::collections::{BTreeMap, BTreeSet};

use redis::{ConnectionAddr, IntoConnectionInfo};
use serde::Deserialize;

use crate::{config::Instance, input::Context, session::Config};

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Settings {
    pub shortcut: char,
    pub discover_cluster: bool,
    pub prefer_cluster: bool,
    pub reuse_cluster_auth: bool,
    pub migrate_timeout_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shortcut: 'c',
            discover_cluster: true,
            prefer_cluster: true,
            reuse_cluster_auth: true,
            migrate_timeout_ms: 5000,
        }
    }
}

pub struct Navigation {
    pub settings: Settings,
    pub instances: BTreeMap<String, Instance>,
    pub resp: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

impl Endpoint {
    pub fn from_addr(addr: &ConnectionAddr) -> Option<Self> {
        match addr {
            ConnectionAddr::Tcp(host, port)
            | ConnectionAddr::TcpTls { host, port, .. } => Some(Self {
                host: host.clone(),
                port: *port,
                tls: matches!(addr, ConnectionAddr::TcpTls { .. }),
            }),
            _ => None,
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let (text, tls) = text.strip_prefix("rediss://").map_or_else(
            || (text.strip_prefix("redis://").unwrap_or(text), false),
            |text| (text, true),
        );
        let (host, port) = text
            .rsplit_once(':')
            .ok_or("expected an instance name, host:port, or host port")?;
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("port must be between 1 and 65535")?;
        if host.is_empty()
            || host.chars().any(|c| {
                c.is_whitespace() || c.is_control() || "@/[]".contains(c)
            })
        {
            return Err("invalid host; connection URLs with credentials are not supported".into());
        }
        Ok(Self {
            host: host.into(),
            port,
            tls,
        })
    }

    pub fn target(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!(
            "{}{host}:{}",
            if self.tls { "rediss://" } else { "" },
            self.port
        )
    }

    fn addr(&self) -> ConnectionAddr {
        if self.tls {
            ConnectionAddr::TcpTls {
                host: self.host.clone(),
                port: self.port,
                insecure: false,
                tls_params: None,
            }
        } else {
            ConnectionAddr::Tcp(self.host.clone(), self.port)
        }
    }
}

/// CLUSTER NODES uses client ports, not the @cluster-bus ports. Skip failed
/// and addressless entries; replicas remain useful for administrative work.
pub fn cluster_nodes(reply: &str, tls: bool) -> Vec<Endpoint> {
    reply
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 8
                || fields[2].split(',').any(|flag| {
                    matches!(flag, "fail" | "fail?" | "handshake" | "noaddr")
                })
                || fields[7] != "connected"
            {
                return None;
            }
            let address = fields[1].split(',').next()?.split('@').next()?;
            let mut endpoint = Endpoint::parse(address).ok()?;
            endpoint.tls = tls;
            Some(endpoint)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn discover(config: &Config) -> Vec<Endpoint> {
    let Ok(mut connection) = config.connect_auxiliary() else {
        return Vec::new();
    };
    let Ok(reply) = redis::cmd("CLUSTER")
        .arg("NODES")
        .query::<String>(&mut connection)
    else {
        return Vec::new();
    };
    cluster_nodes(
        &reply,
        matches!(config.info.addr(), ConnectionAddr::TcpTls { .. }),
    )
}

pub fn is_connect(line: &str) -> bool {
    matches!(line.split_whitespace().next(), Some("\\connect" | "\\c"))
}

pub fn completes(line: &str, ctx: &Context) -> bool {
    (is_connect(line) && ctx.index > 0)
        || (ctx
            .args
            .first()
            .is_some_and(|a| a.eq_ignore_ascii_case(b"MIGRATE"))
            && matches!(ctx.index, 1 | 2 | 4 | 5))
}

impl Navigation {
    fn instance_endpoint(instance: &Instance) -> Endpoint {
        Endpoint {
            host: instance.host.clone().unwrap_or_else(|| "127.0.0.1".into()),
            port: instance.port.unwrap_or(6379),
            tls: instance.tls,
        }
    }

    pub fn candidates(
        &self,
        line: &str,
        ctx: &Context,
        peers: &[Endpoint],
        known: &[Endpoint],
    ) -> Vec<Vec<u8>> {
        let all = ctx.args.get(1).is_some_and(|a| a == b"--all");
        let cluster = ctx.args.get(1).is_some_and(|a| a == b"--cluster");
        let connect = is_connect(line);
        let target_index = 1 + usize::from(all || cluster);
        let mut endpoints = peers.to_vec();
        if !cluster || !connect {
            endpoints
                .extend(self.instances.values().map(Self::instance_endpoint));
            endpoints.extend_from_slice(known);
        }
        let mut values = if connect && ctx.index == target_index {
            let mut values: Vec<_> =
                peers.iter().map(Endpoint::target).collect();
            if !cluster {
                values.extend(self.instances.keys().cloned());
                values.extend(known.iter().map(Endpoint::target));
            }
            if target_index == 1 && ctx.prefix.starts_with(b"-") {
                values.extend(["--all".into(), "--cluster".into(), "-".into()]);
            }
            if all || !self.settings.prefer_cluster {
                values.sort();
            }
            values
        } else if connect && ctx.index == target_index + 1 {
            endpoints
                .iter()
                .filter(|e| ctx.args[target_index] == e.host.as_bytes())
                .map(|e| e.port.to_string())
                .collect()
        } else if connect {
            Vec::new()
        } else {
            match ctx.index {
                1 => endpoints.iter().map(|e| e.host.clone()).collect(),
                2 => endpoints
                    .iter()
                    .filter(|e| ctx.args[1] == e.host.as_bytes())
                    .map(|e| e.port.to_string())
                    .collect(),
                4 => {
                    let mut dbs = vec!["0".into()];
                    dbs.extend(
                        self.instances
                            .values()
                            .filter(|i| {
                                let e = Self::instance_endpoint(i);
                                ctx.args[1] == e.host.as_bytes()
                                    && ctx.args[2]
                                        == e.port.to_string().as_bytes()
                            })
                            .map(|i| i.db.unwrap_or(0).to_string()),
                    );
                    dbs
                }
                5 => vec![self.settings.migrate_timeout_ms.to_string()],
                _ => Vec::new(),
            }
        };
        if !connect && !self.settings.prefer_cluster {
            values.sort();
        }
        let mut seen = BTreeSet::new();
        values
            .into_iter()
            .map(String::into_bytes)
            .filter(|value| {
                value.starts_with(&ctx.prefix) && seen.insert(value.clone())
            })
            .collect()
    }

    pub fn needs_peers(&self, args: &[String]) -> bool {
        if args.first().is_some_and(|arg| arg == "--cluster") {
            return self.settings.discover_cluster;
        }
        let args = if args.first().is_some_and(|arg| arg == "--all") {
            &args[1..]
        } else {
            args
        };
        self.settings.discover_cluster
            && !matches!(args, [target] if target == "-" || self.instances.contains_key(target))
    }

    /// Build unrelated destinations from fresh settings. Only verified cluster
    /// peers may inherit the current connection's credentials and TLS options.
    pub fn resolve(
        &self,
        args: &[String],
        current: &Config,
        peers: &[Endpoint],
    ) -> Result<Config, String> {
        let cluster_only = args.first().is_some_and(|a| a == "--cluster");
        let args = if args
            .first()
            .is_some_and(|a| matches!(a.as_str(), "--all" | "--cluster"))
        {
            &args[1..]
        } else {
            args
        };
        let instance = match args {
            [name] => self.instances.get(name),
            _ => None,
        };
        let endpoint = if let Some(instance) = instance {
            Self::instance_endpoint(instance)
        } else {
            match args {
                [target] => Endpoint::parse(target)?,
                [host, port] => Endpoint::parse(&format!("{host}:{port}"))?,
                _ => return Err("Usage: \\connect [--all|--cluster] name|host:port|host port|-".into()),
            }
        };
        let peer = peers.contains(&endpoint);
        if cluster_only && !peer {
            return Err("target is not a discovered cluster node".into());
        }
        if instance.is_none() && peer {
            let mut config = current.clone();
            let addr = match current.info.addr() {
                ConnectionAddr::TcpTls {
                    insecure,
                    tls_params,
                    ..
                } => ConnectionAddr::TcpTls {
                    host: endpoint.host.clone(),
                    port: endpoint.port,
                    insecure: *insecure,
                    tls_params: tls_params.clone(),
                },
                _ => endpoint.addr(),
            };
            config.info = config.info.set_addr(addr);
            if self.settings.reuse_cluster_auth {
                current.check_auth().map_err(|e| e.to_string())?;
            } else {
                config.binary_auth = false;
                let settings = redis::RedisConnectionInfo::default()
                    .set_protocol(current.info.redis_settings().protocol());
                config.info = config.info.set_redis_settings(settings);
                if let Some(store) = &config.auth_store {
                    store.apply(&mut config.info).map_err(|e| e.to_string())?;
                }
            }
            return Ok(config);
        }
        let mut config = current.clone();
        config.binary_auth = false;
        config.tls = None;
        config.info = (endpoint.host.as_str(), endpoint.port)
            .into_connection_info()
            .map_err(|e| e.to_string())?
            .set_addr(endpoint.addr());
        let resp = instance.and_then(|i| i.resp).unwrap_or(self.resp);
        let mut settings =
            config
                .info
                .redis_settings()
                .clone()
                .set_protocol(if resp == 3 {
                    redis::ProtocolVersion::RESP3
                } else {
                    redis::ProtocolVersion::RESP2
                });
        if let Some(instance) = instance {
            settings = settings.set_db(instance.db.unwrap_or(0));
            if let Some(user) = &instance.user {
                settings = settings.set_username(user);
            }
            if let Some(password) =
                instance.password(|name| std::env::var(name).ok())?
            {
                settings = settings.set_password(password);
            }
        }
        config.info = config.info.set_redis_settings(settings);
        if endpoint.tls {
            config.tls = crate::cli::TlsOptions::default()
                .apply(&mut config.info)
                .map_err(|e| e.to_string())?;
        }
        if let Some(store) = &config.auth_store {
            store.apply(&mut config.info).map_err(|e| e.to_string())?;
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn navigation() -> Navigation {
        let settings = crate::config::Settings::parse(
            "resp = 3\n[instances.qa]\nhost = 'qa.example'\nport = 6380\ndb = 4\nresp = 2\nuser = 'qa-user'\npassword = 'qa-secret'\n[instances.'qa copy']\nhost = 'qa.example'\nport = 6380",
        ).unwrap();
        Navigation {
            settings: settings.navigation,
            instances: settings.instances,
            resp: settings.resp,
        }
    }

    fn config() -> Config {
        Config {
            auth_store: None,
            binary_auth: false,
            info: ("source", 7000)
                .into_connection_info()
                .unwrap()
                .set_redis_settings(
                    redis::RedisConnectionInfo::default()
                        .set_db(2)
                        .set_username("source-user")
                        .set_password("source-secret"),
                ),
            tls: None,
            timeout: std::time::Duration::from_millis(100),
            connect_timeout: Some(std::time::Duration::from_millis(100)),
            name: None,
            cluster: crate::session::ClusterMode::Auto,
            output: crate::output::Options::default(),
            show_pushes: false,
        }
    }

    fn suggestions(
        nav: &Navigation,
        line: &str,
        peers: &[Endpoint],
    ) -> Vec<String> {
        let ctx = crate::input::context(line, line.len());
        assert!(completes(line, &ctx));
        nav.candidates(line, &ctx, peers, &[])
            .into_iter()
            .map(|s| String::from_utf8(s).unwrap())
            .collect()
    }

    #[test]
    fn topology_filters_bad_nodes_and_bus_ports_and_deduplicates() {
        let nodes = "a 127.0.0.1:7000@17000,node-a myself,master - 0 0 1 connected 0-100\n\
            b 2001:db8::1:7001@17001,node-b slave a 0 0 1 connected\n\
            c :0@0 noaddr - 0 0 1 disconnected\n\
            d bad:7002@17002 fail,master - 0 0 1 connected\n\
            e bad:7003@17003 handshake - 0 0 1 connected\n\
            f bad:7004@17004 master - 0 0 1 disconnected\n\
            g bad:7005@17005 fail?,master - 0 0 1 connected\n\
            duplicate 127.0.0.1:7000@17000 master - 0 0 1 connected\n\
            malformed";
        let peers = cluster_nodes(nodes, true);
        assert_eq!(
            peers.iter().map(Endpoint::target).collect::<Vec<_>>(),
            ["rediss://127.0.0.1:7000", "rediss://[2001:db8::1]:7001"]
        );
        assert_eq!(cluster_nodes("", false), Vec::<Endpoint>::new());
    }

    #[test]
    fn endpoint_parsing_round_trips_ipv6_tls_and_rejects_credentials() {
        for target in ["host:6379", "[::1]:7000", "rediss://[2001:db8::1]:6380"]
        {
            let endpoint = Endpoint::parse(target).unwrap();
            assert_eq!(endpoint.target(), target);
        }
        for invalid in [
            "unknown",
            "host:0",
            "host:65536",
            "host:abc",
            ":6379",
            "[::1:7000",
            "host name:6379",
            "redis://user:password@host:6379",
            "redis://host:6379/2",
        ] {
            assert!(Endpoint::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn navigation_scope_priority_prefixes_and_override() {
        let mut nav = navigation();
        let peers = vec![Endpoint::parse("z-node:7001").unwrap()];
        assert_eq!(
            suggestions(&nav, "\\connect ", &peers),
            ["z-node:7001", "qa", "qa copy"]
        );
        assert_eq!(
            suggestions(&nav, "\\c --cluster ", &peers),
            ["z-node:7001"]
        );
        assert_eq!(suggestions(&nav, "\\c --all q", &peers), ["qa", "qa copy"]);
        assert_eq!(suggestions(&nav, "\\connect 'qa c", &peers), ["qa copy"]);
        assert_eq!(suggestions(&nav, "\\connect z-node ", &peers), ["7001"]);
        assert_eq!(
            suggestions(&nav, "\\connect --cluster ", &[]),
            Vec::<String>::new()
        );
        nav.settings.prefer_cluster = false;
        assert_eq!(
            suggestions(&nav, "\\c ", &peers),
            ["qa", "qa copy", "z-node:7001"]
        );
    }

    #[test]
    fn migrate_completes_only_destination_positions_and_never_credentials() {
        let nav = navigation();
        let peers = vec![
            Endpoint::parse("node:7001").unwrap(),
            Endpoint::parse("node:7002").unwrap(),
        ];
        assert_eq!(
            suggestions(&nav, "migrate ", &peers),
            ["node", "qa.example"]
        );
        assert_eq!(
            suggestions(&nav, "MIGRATE node ", &peers),
            ["7001", "7002"]
        );
        assert_eq!(
            suggestions(&nav, "MIGRATE 'qa.example' 63", &peers),
            ["6380"]
        );
        assert_eq!(
            suggestions(&nav, "MIGRATE qa.example 6380 '' ", &peers),
            ["0", "4"]
        );
        assert_eq!(
            suggestions(&nav, "MIGRATE node 7001 key 0 ", &peers),
            ["5000"]
        );
        assert_eq!(
            suggestions(&nav, "MIGRATE unknown ", &peers),
            Vec::<String>::new()
        );
        for line in [
            "MIGRATE node 7001 ",
            "MIGRATE node 7001 '' 0 5000 AUTH ",
            "MIGRATE node 7001 '' 0 5000 KEYS ",
            "GET ",
            "connect ",
            "\\x63onnect ",
        ] {
            assert!(
                !completes(line, &crate::input::context(line, line.len())),
                "{line}"
            );
        }
    }

    #[test]
    fn targets_reset_credentials_db_protocol_and_instances_override_peers() {
        let mut nav = navigation();
        let current = config();
        let target = |value: &str| vec![value.to_owned()];
        let peers = vec![
            Endpoint::parse("peer:7001").unwrap(),
            Endpoint::parse("qa.example:6380").unwrap(),
        ];
        let fresh = nav
            .resolve(&target("other:7001"), &current, &peers)
            .unwrap();
        assert!(fresh.info.redis_settings().username().is_none());
        assert!(fresh.info.redis_settings().password().is_none());
        assert_eq!(fresh.info.redis_settings().db(), 0);
        assert_eq!(
            fresh.info.redis_settings().protocol(),
            redis::ProtocolVersion::RESP3
        );
        let peer = nav.resolve(&target("peer:7001"), &current, &peers).unwrap();
        assert_eq!(
            peer.info.redis_settings().password(),
            Some("source-secret")
        );
        let named = nav.resolve(&target("qa"), &current, &peers).unwrap();
        assert_eq!(named.info.redis_settings().username(), Some("qa-user"));
        assert_eq!(named.info.redis_settings().password(), Some("qa-secret"));
        assert_eq!(named.info.redis_settings().db(), 4);
        assert_eq!(
            named.info.redis_settings().protocol(),
            redis::ProtocolVersion::RESP2
        );
        nav.settings.reuse_cluster_auth = false;
        let peer = nav.resolve(&target("peer:7001"), &current, &peers).unwrap();
        assert!(peer.info.redis_settings().password().is_none());
        assert!(
            nav.resolve(
                &["--cluster".into(), "other:7001".into()],
                &current,
                &peers
            )
            .is_err()
        );
        assert!(nav.resolve(&target("unknown"), &current, &[]).is_err());
        assert!(nav.resolve(&[], &current, &[]).is_err());
    }

    #[test]
    fn navigation_config_validates_and_defaults() {
        for source in [
            "[navigation]\nshortcut = 'cc'",
            "[navigation]\nshortcut = 'C'",
            "[navigation]\nshortcut = 's'",
            "[navigation]\nshortcut = '1'",
            "[navigation]\nmigrate-timeout-ms = 0",
            "[navigation]\nmigrate-timeout-ms = -1",
            "[navigation]\ndiscover-cluster = 'yes'",
            "[navigation]\nunknown = true",
        ] {
            assert!(
                crate::config::Settings::parse(source).is_err(),
                "{source}"
            );
        }
        let settings = crate::config::Settings::parse("[navigation]\nshortcut = 'j'\ndiscover-cluster = false\nprefer-cluster = false\nreuse-cluster-auth = false\nmigrate-timeout-ms = 1234").unwrap();
        assert_eq!(settings.navigation.shortcut, 'j');
        assert!(!settings.navigation.discover_cluster);
        assert!(!settings.navigation.prefer_cluster);
        assert!(!settings.navigation.reuse_cluster_auth);
        assert_eq!(settings.navigation.migrate_timeout_ms, 1234);
    }
}
