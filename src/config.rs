use crate::http;
use crate::model::{parse_destinations, Destination, Secret};
use crate::store::default_data_dir;
use crate::tls::Tls;
use crate::{dashboard_bind_allowed, ingest_bind_allowed};
use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

/// Process configuration. Flags and environment variables are read once here.
#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub ingest_key: Option<Secret>,
    pub data_dir: PathBuf,
    pub destinations: Vec<Destination>,
    pub http: SocketAddr,
    pub token: Option<Secret>,
    pub allowed_hosts: String,
    pub whip_udp: SocketAddr,
    pub whip_ip: Option<IpAddr>,
    pub tls: Tls,
    pub panic_dest: Option<String>,
}

/// Values read from the environment. Tests pass this instead of the process environment.
#[derive(Default)]
pub(crate) struct Env {
    pub listen: Option<String>,
    pub dest: Option<String>,
    pub data_dir: Option<String>,
    pub http: Option<String>,
    pub token: Option<String>,
    pub ingest_key: Option<String>,
    pub allowed_hosts: String,
    pub whip_udp: Option<String>,
    pub whip_ip: Option<String>,
    pub tls_ca: Option<PathBuf>,
    pub panic_dest: Option<String>,
}

impl Env {
    /// Read every variable the process understands. This is the only `std::env` call site.
    pub(crate) fn from_process() -> Self {
        Self {
            listen: std::env::var("STREAMBOT_LISTEN").ok(),
            dest: std::env::var("STREAMBOT_DEST").ok(),
            data_dir: std::env::var("STREAMBOT_DATA_DIR").ok(),
            http: std::env::var("STREAMBOT_HTTP").ok(),
            token: std::env::var("STREAMBOT_DASHBOARD_TOKEN").ok(),
            ingest_key: std::env::var("STREAMBOT_INGEST_KEY").ok(),
            allowed_hosts: std::env::var("STREAMBOT_ALLOWED_HOSTS").unwrap_or_default(),
            whip_udp: std::env::var("STREAMBOT_WHIP_UDP").ok(),
            whip_ip: std::env::var("STREAMBOT_WHIP_IP").ok(),
            tls_ca: std::env::var_os("STREAMBOT_TLS_CA").and_then(nonempty_path),
            panic_dest: std::env::var("SB_TEST_PANIC_DEST").ok(),
        }
    }
}

fn nonempty_path(raw: OsString) -> Option<PathBuf> {
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing value for {0}")]
    Missing(&'static str),
    #[error("show usage")]
    Help,
    #[error("unknown argument {0}")]
    Unknown(String),
    #[error("bad listen address {0}")]
    Listen(String),
    #[error("bad dashboard address {0}")]
    Http(String),
    #[error("bad STREAMBOT_WHIP_UDP {0}")]
    WhipUdp(String),
    #[error("bad STREAMBOT_WHIP_IP {0}")]
    WhipIp(String),
    #[error("{0}")]
    AllowedHosts(String),
    #[error("{0}")]
    Tls(String),
    #[error("{0}")]
    Other(String),
}

impl ConfigError {
    /// CLI and flag failures exit 2. Environment failures that used to surface
    /// from the running process exit 1.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::WhipUdp(_) | Self::WhipIp(_) | Self::AllowedHosts(_) | Self::Tls(_) => 1,
            _ => 2,
        }
    }

    pub fn prints_usage(&self) -> bool {
        self.exit_code() == 2
    }
}

impl Config {
    pub fn from_env(args: impl Iterator<Item = String>) -> Result<Self, ConfigError> {
        let env = Env::from_process();
        Self::parse(args, &env, |name| std::env::var(name).ok())
    }

    pub(crate) fn parse(
        args: impl Iterator<Item = String>,
        env: &Env,
        mut keys: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut listen = env
            .listen
            .clone()
            .unwrap_or_else(|| "127.0.0.1:1935".into());
        let mut http = env.http.clone().unwrap_or_else(|| "127.0.0.1:8080".into());
        let mut token = env.token.clone();
        let mut ingest_key = env.ingest_key.clone();
        let mut data_dir = env.data_dir.clone();
        let mut dests = Vec::new();
        let mut args = args;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => {
                    listen = args.next().ok_or(ConfigError::Missing("--listen"))?;
                }
                "--ingest-key" => {
                    ingest_key = Some(args.next().ok_or(ConfigError::Missing("--ingest-key"))?);
                }
                "--http" => {
                    http = args.next().ok_or(ConfigError::Missing("--http"))?;
                }
                "--dashboard-token" => {
                    token = Some(
                        args.next()
                            .ok_or(ConfigError::Missing("--dashboard-token"))?,
                    );
                }
                "--data-dir" => {
                    data_dir = Some(args.next().ok_or(ConfigError::Missing("--data-dir"))?);
                }
                "--dest" => {
                    dests.push(args.next().ok_or(ConfigError::Missing("--dest"))?);
                }
                "--help" | "-h" => return Err(ConfigError::Help),
                other => return Err(ConfigError::Unknown(other.to_string())),
            }
        }
        let listen = listen
            .parse::<SocketAddr>()
            .map_err(|_| ConfigError::Listen(listen))?;
        let http = http
            .parse::<SocketAddr>()
            .map_err(|_| ConfigError::Http(http))?;
        let token = token.and_then(|token| {
            let token = token.trim().to_string();
            if token.is_empty() {
                None
            } else {
                Some(Secret::new(token))
            }
        });
        let ingest_key = ingest_key.and_then(|key| {
            let key = key.trim().to_string();
            if key.is_empty() {
                None
            } else {
                Some(Secret::new(key))
            }
        });
        dashboard_bind_allowed(http, token.as_ref()).map_err(ConfigError::Other)?;
        ingest_bind_allowed(listen, ingest_key.as_ref().map(Secret::expose))
            .map_err(ConfigError::Other)?;
        let data_dir = match data_dir {
            Some(dir) => PathBuf::from(dir),
            None => default_data_dir().map_err(|err| ConfigError::Other(err.to_string()))?,
        };
        let destinations = if !dests.is_empty() {
            parse_destinations(dests.iter().map(String::as_str), &mut keys)
                .map_err(|err| ConfigError::Other(err.to_string()))?
        } else if let Some(raw) = &env.dest {
            let raws = split_dest_list(raw);
            if raws.is_empty() {
                Vec::new()
            } else {
                parse_destinations(raws.iter().map(String::as_str), &mut keys)
                    .map_err(|err| ConfigError::Other(err.to_string()))?
            }
        } else {
            Vec::new()
        };
        http::validate_allowed_hosts(&env.allowed_hosts).map_err(ConfigError::AllowedHosts)?;
        let whip_udp = parse_whip_udp(env.whip_udp.as_deref())?;
        let whip_ip = parse_whip_ip(env.whip_ip.as_deref())?;
        let tls =
            Tls::build(env.tls_ca.as_deref()).map_err(|err| ConfigError::Tls(err.to_string()))?;
        Ok(Self {
            listen,
            ingest_key,
            data_dir,
            destinations,
            http,
            token,
            allowed_hosts: env.allowed_hosts.clone(),
            whip_udp,
            whip_ip,
            tls,
            panic_dest: env.panic_dest.clone(),
        })
    }
}

fn parse_whip_udp(raw: Option<&str>) -> Result<SocketAddr, ConfigError> {
    let Some(raw) = raw else {
        return Ok(SocketAddr::from(([0, 0, 0, 0], 0)));
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(SocketAddr::from(([0, 0, 0, 0], 0)));
    }
    raw.parse()
        .map_err(|_| ConfigError::WhipUdp(raw.to_string()))
}

fn parse_whip_ip(raw: Option<&str>) -> Result<Option<IpAddr>, ConfigError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse()
        .map(Some)
        .map_err(|_| ConfigError::WhipIp(raw.to_string()))
}

fn split_dest_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn empty_data_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "streambot-parse-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env_with_dir(dir: Option<PathBuf>) -> Env {
        Env {
            data_dir: dir.map(|dir| dir.display().to_string()),
            ..Env::default()
        }
    }

    fn no_keys() -> impl FnMut(&str) -> Option<String> {
        |_: &str| None
    }

    fn parse<'a>(
        args: impl IntoIterator<Item = &'a str>,
        dest_env: Option<&str>,
    ) -> Result<Config, ConfigError> {
        let mut env = env_with_dir(Some(empty_data_dir()));
        env.dest = dest_env.map(str::to_string);
        Config::parse(args.into_iter().map(str::to_string), &env, no_keys())
    }

    #[test]
    fn repeated_dest_flags_override_the_env_list() {
        let config = parse(
            [
                "--listen",
                "127.0.0.1:0",
                "--dest",
                "rtmp://127.0.0.1:1/live/a",
                "--dest",
                "rtmp://127.0.0.1:2/live/b",
            ],
            Some("rtmp://127.0.0.1/live/ignored"),
        )
        .unwrap();
        assert_eq!(config.listen.port(), 0);
        assert_eq!(config.destinations.len(), 2);
        assert_eq!(config.destinations[0].name(), "dest-1");
        assert_eq!(config.destinations[0].key().expose(), "a");
        assert_eq!(config.destinations[1].key().expose(), "b");
    }

    #[test]
    fn env_destinations_are_comma_separated() {
        let config = parse(
            std::iter::empty::<&str>(),
            Some("rtmp://127.0.0.1/live/a, rtmp://127.0.0.1:1936/live/b,"),
        )
        .unwrap();
        assert_eq!(config.listen.port(), 1935);
        assert_eq!(config.destinations.len(), 2);
        assert_eq!(config.destinations[1].url(), "rtmp://127.0.0.1:1936/live");
        assert_eq!(config.destinations[1].key().expose(), "b");
        let empty = parse(std::iter::empty::<&str>(), None).unwrap();
        assert!(empty.destinations.is_empty());
    }

    #[test]
    fn data_dir_flag_overrides_the_env_and_saved_destinations_start_the_process() {
        let dir = empty_data_dir();
        let ignored = empty_data_dir();
        let env = Env {
            data_dir: Some(ignored.display().to_string()),
            ..Env::default()
        };
        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--dest",
                "rtmp://127.0.0.1/live/from-flag",
            ]
            .into_iter()
            .map(str::to_string),
            &env,
            no_keys(),
        )
        .unwrap();
        assert_eq!(config.data_dir, dir);
        assert_eq!(config.destinations.len(), 1);
        assert!(!dir.join("destinations.json").exists());

        let saved = empty_data_dir();
        let store = crate::store::Store::open(&saved).unwrap();
        store
            .add(
                "saved",
                "rtmp://127.0.0.1/live",
                Secret::new("saved-key-not-on-cli"),
            )
            .unwrap();
        drop(store);
        let env = env_with_dir(Some(saved.clone()));
        let config = Config::parse(std::iter::empty(), &env, no_keys()).unwrap();
        assert!(config.destinations.is_empty());
        assert_eq!(config.data_dir, saved);
    }

    #[test]
    fn non_loopback_dashboard_requires_a_token() {
        let dir = empty_data_dir();
        let env = env_with_dir(Some(dir.clone()));
        let err = match Config::parse(
            [
                "--http",
                "0.0.0.0:8080",
                "--dest",
                "rtmp://127.0.0.1/live/k",
            ]
            .into_iter()
            .map(str::to_string),
            &env,
            no_keys(),
        ) {
            Err(err) => err,
            Ok(_) => panic!("non-loopback dashboard was accepted without a token"),
        };
        let err = err.to_string();
        assert!(err.contains("non-loopback"), "{err}");
        assert!(err.contains("dashboard-token"), "{err}");

        let mut env = env_with_dir(Some(dir.clone()));
        env.token = Some("  from-env  ".into());
        let config = Config::parse(
            ["--http", "[::1]:9090", "--dest", "rtmp://127.0.0.1/live/k"]
                .into_iter()
                .map(str::to_string),
            &env,
            no_keys(),
        )
        .unwrap();
        assert!(config.http.ip().is_loopback());
        assert_eq!(config.http.port(), 9090);
        assert_eq!(config.token.as_ref().map(Secret::expose), Some("from-env"));

        let mut env = env_with_dir(Some(dir));
        env.token = Some("from-env".into());
        let config = Config::parse(
            [
                "--http",
                "0.0.0.0:8080",
                "--dashboard-token",
                "from-flag",
                "--dest",
                "rtmp://127.0.0.1/live/k",
            ]
            .into_iter()
            .map(str::to_string),
            &env,
            no_keys(),
        )
        .unwrap();
        assert_eq!(config.token.as_ref().map(Secret::expose), Some("from-flag"));
    }

    #[test]
    fn default_listen_is_loopback_and_a_public_bind_requires_an_ingest_key() {
        let dir = empty_data_dir();
        let env = env_with_dir(Some(dir.clone()));
        let config = Config::parse(std::iter::empty(), &env, no_keys()).unwrap();
        assert_eq!(
            config.listen,
            "127.0.0.1:1935".parse::<SocketAddr>().unwrap()
        );
        assert!(config.ingest_key.is_none());

        let mut env = env_with_dir(Some(dir.clone()));
        env.ingest_key = Some("   ".into());
        let err = match Config::parse(
            ["--listen", "0.0.0.0:1935"].into_iter().map(str::to_string),
            &env,
            no_keys(),
        ) {
            Err(err) => err,
            Ok(_) => panic!("public ingest was accepted without a key"),
        };
        assert_eq!(
            err.to_string(),
            "refusing to bind ingest on 0.0.0.0:1935: a non-loopback address requires --ingest-key or STREAMBOT_INGEST_KEY"
        );

        let mut env = env_with_dir(Some(dir.clone()));
        env.ingest_key = Some("from-env".into());
        let config = Config::parse(
            ["--listen", "192.0.2.10:1935", "--ingest-key", "from-flag"]
                .into_iter()
                .map(str::to_string),
            &env,
            no_keys(),
        )
        .unwrap();
        let key = config.ingest_key.unwrap();
        assert_eq!(key.expose(), "from-flag");
        assert_eq!(key.to_string(), "[redacted]");

        let mut env = env_with_dir(Some(dir.clone()));
        env.ingest_key = Some("  from-env  ".into());
        let config = Config::parse(
            ["--listen", "[::1]:1935"].into_iter().map(str::to_string),
            &env,
            no_keys(),
        )
        .unwrap();
        assert!(config.listen.ip().is_loopback());
        assert_eq!(config.ingest_key.unwrap().expose(), "from-env");

        let missing = match Config::parse(
            ["--ingest-key"].into_iter().map(str::to_string),
            &env_with_dir(Some(dir)),
            no_keys(),
        ) {
            Err(err) => err,
            Ok(_) => panic!("--ingest-key without a value was accepted"),
        };
        assert_eq!(missing.to_string(), "missing value for --ingest-key");
    }

    #[test]
    fn named_dest_keeps_a_comma_key_out_of_the_url() {
        let dir = empty_data_dir();
        let mut env = env_with_dir(Some(dir.clone()));
        env.dest = Some("rtmp://127.0.0.1/live/ignored".into());
        let config = Config::parse(
            [
                "--listen",
                "127.0.0.1:0",
                "--dest",
                "twitch=rtmps://live.example/app",
            ]
            .into_iter()
            .map(str::to_string),
            &env,
            |var: &str| {
                if var.contains("TWITCH") && var.ends_with("_KEY") {
                    Some("comma,key".into())
                } else {
                    None
                }
            },
        )
        .unwrap();
        assert_eq!(config.destinations.len(), 1);
        assert_eq!(config.destinations[0].name(), "twitch");
        assert_eq!(config.destinations[0].url(), "rtmps://live.example:443/app");
        assert_eq!(config.destinations[0].key().expose(), "comma,key");
        assert!(config.destinations[0].url().starts_with("rtmps://"));

        let err = match Config::parse(
            ["--dest", "edge=rtmp://user:s3cret@127.0.0.1/live"]
                .into_iter()
                .map(str::to_string),
            &env_with_dir(Some(dir)),
            |_: &str| Some("k".into()),
        ) {
            Err(err) => err,
            Ok(_) => panic!("userinfo in the server URL was accepted"),
        };
        let err = err.to_string();
        assert!(err.contains("user:password@"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn defaults_and_invalid_env_name_the_variable() {
        let dir = empty_data_dir();
        let config = Config::parse(
            std::iter::empty(),
            &env_with_dir(Some(dir.clone())),
            no_keys(),
        )
        .unwrap();
        assert_eq!(
            config.listen,
            "127.0.0.1:1935".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(config.http, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        assert_eq!(config.whip_udp, SocketAddr::from(([0, 0, 0, 0], 0)));
        assert!(config.whip_ip.is_none());
        assert!(config.panic_dest.is_none());
        assert!(config.allowed_hosts.is_empty());

        let mut udp = env_with_dir(Some(dir.clone()));
        udp.whip_udp = Some("  ".into());
        let blank = Config::parse(std::iter::empty(), &udp, no_keys()).unwrap();
        assert_eq!(blank.whip_udp, SocketAddr::from(([0, 0, 0, 0], 0)));

        let mut udp = env_with_dir(Some(dir.clone()));
        udp.whip_udp = Some("127.0.0.1:9".into());
        udp.whip_ip = Some("192.0.2.10".into());
        let valid = Config::parse(std::iter::empty(), &udp, no_keys()).unwrap();
        assert_eq!(valid.whip_udp, "127.0.0.1:9".parse::<SocketAddr>().unwrap());
        assert_eq!(valid.whip_ip, Some("192.0.2.10".parse().unwrap()));

        let mut bad = env_with_dir(Some(dir.clone()));
        bad.whip_udp = Some("not-a-socket".into());
        let err = Config::parse(std::iter::empty(), &bad, no_keys()).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(!err.prints_usage());
        assert_eq!(err.to_string(), "bad STREAMBOT_WHIP_UDP not-a-socket");

        let mut bad = env_with_dir(Some(dir.clone()));
        bad.whip_ip = Some("not-an-ip".into());
        let err = Config::parse(std::iter::empty(), &bad, no_keys()).unwrap_err();
        assert_eq!(err.to_string(), "bad STREAMBOT_WHIP_IP not-an-ip");
        assert_eq!(err.exit_code(), 1);

        let mut bad = env_with_dir(Some(dir.clone()));
        bad.allowed_hosts = "bad host".into();
        let err = Config::parse(std::iter::empty(), &bad, no_keys()).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("bad STREAMBOT_ALLOWED_HOSTS"), "{text}");
        assert!(text.contains("bad host"), "{text}");
        assert_eq!(err.exit_code(), 1);

        let mut bad = env_with_dir(Some(dir));
        bad.tls_ca = Some(PathBuf::from("/no/such/streambot-ca.pem"));
        let err = Config::parse(std::iter::empty(), &bad, no_keys()).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("STREAMBOT_TLS_CA"), "{text}");
        assert!(text.contains("streambot-ca.pem"), "{text}");
        assert_eq!(err.exit_code(), 1);
    }
}
