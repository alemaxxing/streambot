use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use streambot::{default_data_dir, parse_destinations, Destination, Store};

struct Config {
    listen: SocketAddr,
    data_dir: PathBuf,
    destinations: Vec<Destination>,
}

fn main() {
    let config = match Config::parse(
        env::args().skip(1),
        env::var("STREAMBOT_LISTEN").ok(),
        env::var("STREAMBOT_DEST").ok(),
        env::var("STREAMBOT_DATA_DIR").ok(),
    ) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("streambot: {err}");
            eprintln!(
                "usage: streambot [--listen 0.0.0.0:1935] [--data-dir DIR] [--dest rtmp://host:1935/app/key ...]"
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
    let ephemeral = config.destinations;
    let listen = config.listen;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(streambot::run(listen, store, ephemeral))
}

impl Config {
    fn parse(
        mut args: impl Iterator<Item = String>,
        listen_env: Option<String>,
        dest_env: Option<String>,
        data_dir_env: Option<String>,
    ) -> Result<Self, String> {
        let mut listen = listen_env.unwrap_or_else(|| "0.0.0.0:1935".into());
        let mut data_dir = data_dir_env;
        let mut dests = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => {
                    listen = args.next().ok_or("missing value for --listen")?;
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
        let data_dir = match data_dir {
            Some(dir) => PathBuf::from(dir),
            None => default_data_dir()?,
        };
        let destinations = if !dests.is_empty() {
            parse_destinations(dests.iter().map(String::as_str))?
        } else if let Some(env) = dest_env {
            let raws = split_dest_list(&env);
            if raws.is_empty() {
                Vec::new()
            } else {
                parse_destinations(raws.iter().map(String::as_str))?
            }
        } else {
            Vec::new()
        };
        if destinations.is_empty() {
            let saved = data_dir.join("destinations.json");
            if !saved.is_file() {
                return Err("missing --dest or STREAMBOT_DEST".into());
            }
            let store = Store::open(&data_dir)?;
            if store.list()?.is_empty() {
                return Err("missing --dest or STREAMBOT_DEST".into());
            }
        }
        Ok(Self {
            listen,
            data_dir,
            destinations,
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

    fn parse<'a>(
        args: impl IntoIterator<Item = &'a str>,
        dest_env: Option<&str>,
    ) -> Result<Config, String> {
        Config::parse(
            args.into_iter().map(str::to_string),
            None,
            dest_env.map(str::to_string),
            Some(empty_data_dir().display().to_string()),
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
        assert_eq!(config.destinations[0].name, "dest-1");
        assert_eq!(config.destinations[0].key.expose(), "a");
        assert_eq!(config.destinations[1].key.expose(), "b");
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
        assert_eq!(config.destinations[1].url, "rtmp://127.0.0.1:1936/live");
        assert_eq!(config.destinations[1].key.expose(), "b");
        assert!(parse(std::iter::empty::<&str>(), None).is_err());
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
            None,
            Some(ignored.display().to_string()),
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
            None,
            Some(saved.display().to_string()),
        )
        .unwrap();
        assert!(config.destinations.is_empty());
        assert_eq!(config.data_dir, saved);
    }
}
