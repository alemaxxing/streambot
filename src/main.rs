mod ingest;
mod model;
mod relay;
mod rtmp;
mod session;

use model::{parse_destination, Destination};
use std::env;
use std::net::SocketAddr;
use std::sync::Weak;
use tokio::sync::mpsc;

struct Config {
    listen: SocketAddr,
    destination: Destination,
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
            eprintln!("usage: streambot --listen 0.0.0.0:1935 --dest rtmp://host:1935/app/key");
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
        let destination = config.destination;
        let relay = tokio::spawn(async move { relay::run(destination, rx).await });
        let result = ingest::serve(config.listen, tx).await;
        let _ = relay.await;
        result
    })
}

impl Config {
    fn parse(
        args: impl Iterator<Item = String>,
        listen_env: Option<String>,
        dest_env: Option<String>,
    ) -> Result<Self, String> {
        let mut listen = listen_env.unwrap_or_else(|| "0.0.0.0:1935".into());
        let mut dest = dest_env;
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => {
                    listen = args.next().ok_or("missing value for --listen")?;
                }
                "--dest" => {
                    dest = Some(args.next().ok_or("missing value for --dest")?);
                }
                "--help" | "-h" => return Err("show usage".into()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let listen = listen
            .parse::<SocketAddr>()
            .map_err(|_| format!("bad listen address {listen}"))?;
        let destination = parse_destination(&dest.ok_or("missing --dest or STREAMBOT_DEST")?)?;
        Ok(Self {
            listen,
            destination,
        })
    }
}
