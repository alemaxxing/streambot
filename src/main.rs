mod ingest;
mod model;
mod relay;
mod rtmp;
mod session;

use model::{parse_destinations, Destination};
use std::env;
use std::net::SocketAddr;
use std::sync::Weak;
use tokio::sync::mpsc;

struct Config {
    listen: SocketAddr,
    destinations: Vec<Destination>,
}

fn main() {
    let config = match Config::parse(
        env::args().skip(1),
        env::var("STREAMBOT_LISTEN").ok(),
        env::var("STREAMBOT_DEST").ok(),
    ) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("streambot: {err}");
            eprintln!(
                "usage: streambot --listen 0.0.0.0:1935 --dest rtmp://host:1935/app/key [--dest ...]"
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let (tx, rx) = mpsc::channel::<Weak<session::Fanout>>(4);
        let destinations = config.destinations;
        let relay = tokio::spawn(async move { relay::run(destinations, rx).await });
        let result = ingest::serve(config.listen, tx).await;
        let _ = relay.await;
        result
    })
}

impl Config {
    fn parse(
        mut args: impl Iterator<Item = String>,
        listen_env: Option<String>,
        dest_env: Option<String>,
    ) -> Result<Self, String> {
        let mut listen = listen_env.unwrap_or_else(|| "0.0.0.0:1935".into());
        let mut dests = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => {
                    listen = args.next().ok_or("missing value for --listen")?;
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
        let destinations = if dests.is_empty() {
            let env = dest_env.ok_or("missing --dest or STREAMBOT_DEST")?;
            let raws = split_dest_list(&env);
            parse_destinations(raws.iter().map(String::as_str))?
        } else {
            parse_destinations(dests.iter().map(String::as_str))?
        };
        Ok(Self {
            listen,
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

    fn parse<'a>(
        args: impl IntoIterator<Item = &'a str>,
        dest_env: Option<&str>,
    ) -> Result<Config, String> {
        Config::parse(
            args.into_iter().map(str::to_string),
            None,
            dest_env.map(str::to_string),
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
}
