use std::sync::Arc;
use streambot::{Config, Service, Store};

fn main() {
    let config = match Config::from_env(std::env::args().skip(1)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("streambot: {err}");
            if err.prints_usage() {
                // "--help" and "-h" are parsed with the other flags in config.
                eprintln!(
                    "usage: streambot [--listen 127.0.0.1:1935] [--ingest-key KEY] [--http 127.0.0.1:8080] [--dashboard-token TOKEN] [--data-dir DIR] [--dest name=rtmp://host:1935/app ...]"
                );
            }
            std::process::exit(err.exit_code());
        }
    };
    if let Err(err) = run(config) {
        eprintln!("streambot: {err}");
        std::process::exit(1);
    }
}

fn run(config: Config) -> anyhow::Result<()> {
    let store = Arc::new(Store::open(&config.data_dir).map_err(anyhow::Error::msg)?);
    let service = Service {
        listen: config.listen,
        http: config.http,
        token: config.token,
        ingest_key: config.ingest_key,
        store,
        destinations: config.destinations,
        allowed_hosts: config.allowed_hosts,
        whip_udp: config.whip_udp,
        whip_ip: config.whip_ip,
        tls: config.tls,
        panic_dest: config.panic_dest,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::msg)?;
    let result = runtime.block_on(async {
        tokio::select! {
            biased;
            result = streambot::run(service) => result.map_err(anyhow::Error::msg),
            stop = shutdown_signal() => stop,
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

async fn shutdown_signal() -> anyhow::Result<()> {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|err| anyhow::anyhow!("sigterm handler: {err}"))?;
        tokio::select! {
            result = ctrl_c => result.map_err(|err| anyhow::anyhow!("ctrl-c handler: {err}")),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c
            .await
            .map_err(|err| anyhow::anyhow!("ctrl-c handler: {err}"))
    }
}
