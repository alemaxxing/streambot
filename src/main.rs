use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use streambot::{
    dashboard_bind_allowed, default_data_dir, ingest_bind_allowed, parse_destinations, Dashboard,
    Destination, Secret, Store,
};

struct Config {
    listen: SocketAddr,
    ingest_key: Option<Secret>,
    data_dir: PathBuf,
    destinations: Vec<Destination>,
    http: SocketAddr,
    token: Option<Secret>,
}

struct CliDests<F> {
    env: Option<String>,
    keys: F,
}

fn main() {
    let config = match Config::parse(
        env::args().skip(1),
        env::var("STREAMBOT_LISTEN").ok(),
        CliDests {
            env: env::var("STREAMBOT_DEST").ok(),
            keys: |name: &str| env::var(name).ok(),
        },
        env::var("STREAMBOT_DATA_DIR").ok(),
        env::var("STREAMBOT_HTTP").ok(),
        env::var("STREAMBOT_DASHBOARD_TOKEN").ok(),
        env::var("STREAMBOT_INGEST_KEY").ok(),
    ) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("streambot: {err}");
            eprintln!(
                "usage: streambot [--listen 127.0.0.1:1935] [--ingest-key KEY] [--http 127.0.0.1:8080] [--dashboard-token TOKEN] [--data-dir DIR] [--dest name=rtmp://host:1935/app ...]"
            );
            std::process::exit(2);
        }
    };
    if let Err(err) = run(config) {
        eprintln!("streambot: {err}");
        std::process::exit(1);
    }
}

fn run(config: Config) -> Result<(), String> {
    let store = Arc::new(Store::open(&config.data_dir)?);
    let dashboard = Dashboard {
        bind: config.http,
        token: config.token,
    };
    let ephemeral = config.destinations;
    let listen = config.listen;
    let ingest_key = config.ingest_key;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = runtime.block_on(async {
        tokio::select! {
            biased;
            result = streambot::run(listen, store, ephemeral, dashboard, ingest_key) => result,
            stop = shutdown_signal() => stop,
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

async fn shutdown_signal() -> Result<(), String> {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|err| format!("sigterm handler: {err}"))?;
        tokio::select! {
            result = ctrl_c => result.map_err(|err| format!("ctrl-c handler: {err}")),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await.map_err(|err| format!("ctrl-c handler: {err}"))
    }
}

impl Config {
    fn parse(
        mut args: impl Iterator<Item = String>,
        listen_env: Option<String>,
        mut dests_in: CliDests<impl FnMut(&str) -> Option<String>>,
        data_dir_env: Option<String>,
        http_env: Option<String>,
        token_env: Option<String>,
        ingest_key_env: Option<String>,
    ) -> Result<Self, String> {
        let mut listen = listen_env.unwrap_or_else(|| "127.0.0.1:1935".into());
        let mut http = http_env.unwrap_or_else(|| "127.0.0.1:8080".into());
        let mut token = token_env;
        let mut ingest_key = ingest_key_env;
        let mut data_dir = data_dir_env;
        let mut dests = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => {
                    listen = args.next().ok_or("missing value for --listen")?;
                }
                "--ingest-key" => {
                    ingest_key = Some(args.next().ok_or("missing value for --ingest-key")?);
                }
                "--http" => {
                    http = args.next().ok_or("missing value for --http")?;
                }
                "--dashboard-token" => {
                    token = Some(args.next().ok_or("missing value for --dashboard-token")?);
                }
                "--data-dir" => {
                    data_dir = Some(args.next().ok_or("missing value for --data-dir")?);
                }
                "--dest" => {
                    dests.push(args.next().ok_or("missing value for --dest")?);
                }
                "--help" | "-h" => return Err("show usage".into()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let listen = listen
            .parse::<SocketAddr>()
            .map_err(|_| format!("bad listen address {listen}"))?;
        let http = http
            .parse::<SocketAddr>()
            .map_err(|_| format!("bad dashboard address {http}"))?;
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
        dashboard_bind_allowed(http, token.as_ref())?;
        ingest_bind_allowed(listen, ingest_key.as_ref().map(Secret::expose))?;
        let data_dir = match data_dir {
            Some(dir) => PathBuf::from(dir),
            None => default_data_dir()?,
        };
        let destinations = if !dests.is_empty() {
            parse_destinations(dests.iter().map(String::as_str), &mut dests_in.keys)?
        } else if let Some(env) = dests_in.env {
            let raws = split_dest_list(&env);
            if raws.is_empty() {
                Vec::new()
            } else {
                parse_destinations(raws.iter().map(String::as_str), &mut dests_in.keys)?
            }
        } else {
            Vec::new()
        };
        Ok(Self {
            listen,
            ingest_key,
            data_dir,
            destinations,
            http,
            token,
        })
    }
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

    fn no_keys() -> impl FnMut(&str) -> Option<String> {
        |_: &str| None
    }

    fn cli_dests(env: Option<String>) -> CliDests<impl FnMut(&str) -> Option<String>> {
        CliDests {
            env,
            keys: no_keys(),
        }
    }

    fn parse<'a>(
        args: impl IntoIterator<Item = &'a str>,
        dest_env: Option<&str>,
    ) -> Result<Config, String> {
        Config::parse(
            args.into_iter().map(str::to_string),
            None,
            CliDests {
                env: dest_env.map(str::to_string),
                keys: no_keys(),
            },
            Some(empty_data_dir().display().to_string()),
            None,
            None,
            None,
        )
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
        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--dest",
                "rtmp://127.0.0.1/live/from-flag",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            Some(ignored.display().to_string()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.data_dir, dir);
        assert_eq!(config.destinations.len(), 1);
        assert!(!dir.join("destinations.json").exists());

        let saved = empty_data_dir();
        let store = Store::open(&saved).unwrap();
        store
            .add(
                "saved",
                "rtmp://127.0.0.1/live",
                streambot::Secret::new("saved-key-not-on-cli"),
            )
            .unwrap();
        drop(store);
        let config = Config::parse(
            std::iter::empty(),
            None,
            cli_dests(None),
            Some(saved.display().to_string()),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(config.destinations.is_empty());
        assert_eq!(config.data_dir, saved);
    }

    #[test]
    fn non_loopback_dashboard_requires_a_token() {
        let dir = empty_data_dir();
        let err = match Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--http",
                "0.0.0.0:8080",
                "--dest",
                "rtmp://127.0.0.1/live/k",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            None,
        ) {
            Err(err) => err,
            Ok(_) => panic!("non-loopback dashboard was accepted without a token"),
        };
        assert!(err.contains("non-loopback"), "{err}");
        assert!(err.contains("dashboard-token"), "{err}");

        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--http",
                "[::1]:9090",
                "--dest",
                "rtmp://127.0.0.1/live/k",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            Some("  from-env  ".into()),
            None,
        )
        .unwrap();
        assert!(config.http.ip().is_loopback());
        assert_eq!(config.http.port(), 9090);
        assert_eq!(config.token.as_ref().map(Secret::expose), Some("from-env"));

        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--http",
                "0.0.0.0:8080",
                "--dashboard-token",
                "from-flag",
                "--dest",
                "rtmp://127.0.0.1/live/k",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            Some("from-env".into()),
            None,
        )
        .unwrap();
        assert_eq!(config.token.as_ref().map(Secret::expose), Some("from-flag"));
    }

    #[test]
    fn default_listen_is_loopback_and_a_public_bind_requires_an_ingest_key() {
        let dir = empty_data_dir();
        let config = Config::parse(
            ["--data-dir", dir.to_str().unwrap()]
                .into_iter()
                .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            config.listen,
            "127.0.0.1:1935".parse::<SocketAddr>().unwrap()
        );
        assert!(config.ingest_key.is_none());

        let err = match Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--listen",
                "0.0.0.0:1935",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            Some("   ".into()),
        ) {
            Err(err) => err,
            Ok(_) => panic!("public ingest was accepted without a key"),
        };
        assert_eq!(
            err,
            "refusing to bind ingest on 0.0.0.0:1935: a non-loopback address requires --ingest-key or STREAMBOT_INGEST_KEY"
        );

        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--listen",
                "192.0.2.10:1935",
                "--ingest-key",
                "from-flag",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            Some("from-env".into()),
        )
        .unwrap();
        let key = config.ingest_key.unwrap();
        assert_eq!(key.expose(), "from-flag");
        assert_eq!(key.to_string(), "[redacted]");

        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--listen",
                "[::1]:1935",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            Some("  from-env  ".into()),
        )
        .unwrap();
        assert!(config.listen.ip().is_loopback());
        assert_eq!(config.ingest_key.unwrap().expose(), "from-env");

        let missing = match Config::parse(
            ["--data-dir", dir.to_str().unwrap(), "--ingest-key"]
                .into_iter()
                .map(str::to_string),
            None,
            cli_dests(None),
            None,
            None,
            None,
            None,
        ) {
            Err(err) => err,
            Ok(_) => panic!("--ingest-key without a value was accepted"),
        };
        assert_eq!(missing, "missing value for --ingest-key");
    }

    #[test]
    fn named_dest_keeps_a_comma_key_out_of_the_url() {
        let dir = empty_data_dir();
        let config = Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--listen",
                "127.0.0.1:0",
                "--dest",
                "twitch=rtmps://live.example/app",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            CliDests {
                env: Some("rtmp://127.0.0.1/live/ignored".into()),
                keys: |var: &str| {
                    if var.contains("TWITCH") && var.ends_with("_KEY") {
                        Some("comma,key".into())
                    } else {
                        None
                    }
                },
            },
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.destinations.len(), 1);
        assert_eq!(config.destinations[0].name(), "twitch");
        assert_eq!(config.destinations[0].url(), "rtmps://live.example:443/app");
        assert_eq!(config.destinations[0].key().expose(), "comma,key");
        assert!(config.destinations[0].url().starts_with("rtmps://"));

        let err = match Config::parse(
            [
                "--data-dir",
                dir.to_str().unwrap(),
                "--dest",
                "edge=rtmp://user:s3cret@127.0.0.1/live",
            ]
            .into_iter()
            .map(str::to_string),
            None,
            CliDests {
                env: None,
                keys: |_: &str| Some("k".into()),
            },
            None,
            None,
            None,
            None,
        ) {
            Err(err) => err,
            Ok(_) => panic!("userinfo in the server URL was accepted"),
        };
        assert!(err.contains("user:password@"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
    }
}
