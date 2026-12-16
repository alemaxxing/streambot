mod flv;
mod http;
mod ingest;
mod model;
mod presets;
mod relay;
mod rtmp;
mod session;
mod source;
mod status;
mod store;
mod task;
mod timeouts;
mod tls;
mod whip;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;

pub use model::{parse_destinations, CliId, DestId, Destination, Secret, StoredId};
pub use store::{default_data_dir, Store};

/// HTTP dashboard bind. A non-loopback address requires `token`.
pub struct Dashboard {
    pub bind: SocketAddr,
    pub token: Option<Secret>,
}

pub fn dashboard_bind_allowed(bind: SocketAddr, token: Option<&Secret>) -> Result<(), String> {
    let has_token = token.is_some_and(|token| !token.expose().is_empty());
    if bind.ip().is_loopback() || has_token {
        Ok(())
    } else {
        Err(format!(
            "refusing to bind the dashboard on {bind}: a non-loopback address requires --dashboard-token or STREAMBOT_DASHBOARD_TOKEN"
        ))
    }
}

/// RTMP ingest bind. A non-loopback address requires `key`.
pub fn ingest_bind_allowed(bind: SocketAddr, key: Option<&str>) -> Result<(), String> {
    let has_key = key.is_some_and(|key| !key.is_empty());
    if bind.ip().is_loopback() || has_key {
        Ok(())
    } else {
        Err(format!(
            "refusing to bind ingest on {bind}: a non-loopback address requires --ingest-key or STREAMBOT_INGEST_KEY"
        ))
    }
}

/// Run ingest, the relay, and the dashboard until ingest stops.
///
/// `store` is the saved destination set. `ephemeral` is this process's
/// `--dest` / `STREAMBOT_DEST` list and is not written to the store.
/// Store changes start and stop individual destination tasks while ingest
/// stays up.
pub async fn run(
    listen: SocketAddr,
    store: Arc<Store>,
    ephemeral: Vec<Destination>,
    dashboard: Dashboard,
    ingest_key: Option<Secret>,
) -> Result<(), String> {
    let token = dashboard.token.and_then(trim_secret);
    dashboard_bind_allowed(dashboard.bind, token.as_ref())?;
    ingest_bind_allowed(listen, ingest_key.as_ref().map(Secret::expose))?;
    let relay = Arc::new(status::RelaySwitch::new());
    let board = Arc::new(status::Board::new(Arc::clone(&relay)));
    let slot = source::SourceSlot::new();
    let rtmp = TcpListener::bind(listen)
        .await
        .map_err(|err| format!("bind {listen}: {err}"))?;
    let http = TcpListener::bind(dashboard.bind)
        .await
        .map_err(|err| format!("bind dashboard {}: {err}", dashboard.bind))?;
    let whip_sock = UdpSocket::bind(whip_udp()?)
        .await
        .map_err(|err| format!("bind whip udp: {err}"))?;
    let rtmp_addr = rtmp.local_addr().map_err(|err| err.to_string())?;
    let http_addr = http.local_addr().map_err(|err| err.to_string())?;
    let whip_addr = whip_sock.local_addr().map_err(|err| err.to_string())?;
    println!("listening {rtmp_addr}");
    println!("dashboard http://{http_addr}");
    println!("whip udp {whip_addr}");
    let (tx, rx) = mpsc::channel(4);
    let whip = whip::WhipHub::new(
        whip_sock,
        Arc::clone(&slot),
        tx.clone(),
        Arc::clone(&board),
        whip_ip()?,
    )?;
    let listen_info = http::ListenInfo::from_bound(rtmp_addr, ingest_key.clone());
    let hosts = http::HostAllow::from_bound(http_addr, &allowed_hosts())?;
    let app = http::router(
        Arc::clone(&store),
        Arc::clone(&board),
        Arc::clone(&relay),
        token,
        whip,
        listen_info,
        hosts,
        ephemeral.clone(),
    );
    let mut tasks = tokio::task::JoinSet::new();
    let relayed = relay.subscribe();
    let ingest_board = Arc::clone(&board);
    let (ingest_done_tx, ingest_done_rx) = tokio::sync::oneshot::channel();
    tasks.spawn(async move {
        if let Err(err) = axum::serve(
            http,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            eprintln!("streambot: dashboard stopped: {err}");
        }
    });
    tasks.spawn(async move {
        relay::run(store, ephemeral, rx, board, relayed).await;
    });
    tasks.spawn(async move {
        let result = ingest::serve(rtmp, tx, ingest_board, slot, ingest_key).await;
        let _ = ingest_done_tx.send(result);
    });
    let result = match ingest_done_rx.await {
        Ok(result) => result,
        Err(_) => Err("ingest stopped".into()),
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

fn trim_secret(token: Secret) -> Option<Secret> {
    let trimmed = token.expose().trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == token.expose().len() {
        Some(token)
    } else {
        Some(Secret::new(trimmed.to_string()))
    }
}

fn allowed_hosts() -> String {
    std::env::var("STREAMBOT_ALLOWED_HOSTS").unwrap_or_default()
}

fn whip_udp() -> Result<SocketAddr, String> {
    match std::env::var("STREAMBOT_WHIP_UDP") {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(SocketAddr::from(([0, 0, 0, 0], 0)))
            } else {
                value
                    .parse()
                    .map_err(|_| format!("bad STREAMBOT_WHIP_UDP {value}"))
            }
        }
        Err(_) => Ok(SocketAddr::from(([0, 0, 0, 0], 0))),
    }
}

fn whip_ip() -> Result<Option<IpAddr>, String> {
    match std::env::var("STREAMBOT_WHIP_IP") {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                value
                    .parse()
                    .map(Some)
                    .map_err(|_| format!("bad STREAMBOT_WHIP_IP {value}"))
            }
        }
        Err(_) => Ok(None),
    }
}
