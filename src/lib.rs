mod http;
mod ingest;
mod model;
mod presets;
mod relay;
mod rtmp;
mod session;
mod status;
mod store;
mod tls;

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

pub use model::{parse_destinations, Destination, Secret};
pub use store::{default_data_dir, Store};

/// HTTP dashboard bind. A non-loopback address requires `token`.
pub struct Dashboard {
    pub bind: SocketAddr,
    pub token: Option<String>,
}

pub fn dashboard_bind_allowed(bind: SocketAddr, token: Option<&str>) -> Result<(), String> {
    let has_token = token.is_some_and(|token| !token.is_empty());
    if bind.ip().is_loopback() || has_token {
        Ok(())
    } else {
        Err(format!(
            "refusing to bind the dashboard on {bind}: a non-loopback address requires --dashboard-token or STREAMBOT_DASHBOARD_TOKEN"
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
) -> Result<(), String> {
    let token = dashboard.token.and_then(|token| {
        let token = token.trim().to_string();
        if token.is_empty() {
            None
        } else {
            Some(token)
        }
    });
    dashboard_bind_allowed(dashboard.bind, token.as_deref())?;
    let relay = Arc::new(status::RelaySwitch::new());
    let board = Arc::new(status::Board::new(Arc::clone(&relay)));
    let rtmp = TcpListener::bind(listen)
        .await
        .map_err(|err| format!("bind {listen}: {err}"))?;
    let http = TcpListener::bind(dashboard.bind)
        .await
        .map_err(|err| format!("bind dashboard {}: {err}", dashboard.bind))?;
    let rtmp_addr = rtmp.local_addr().map_err(|err| err.to_string())?;
    let http_addr = http.local_addr().map_err(|err| err.to_string())?;
    println!("listening {rtmp_addr}");
    println!("dashboard http://{http_addr}");
    let app = http::router(
        Arc::clone(&store),
        Arc::clone(&board),
        Arc::clone(&relay),
        token,
    );
    let dashboard_task = tokio::spawn(async move {
        if let Err(err) = axum::serve(http, app).await {
            eprintln!("streambot: dashboard stopped: {err}");
        }
    });
    let (tx, rx) = mpsc::channel(4);
    let relayed = relay.subscribe();
    let ingest_board = Arc::clone(&board);
    let relay_task = tokio::spawn(async move {
        relay::run(store, ephemeral, rx, board, relayed).await;
    });
    let result = ingest::serve(rtmp, tx, ingest_board).await;
    dashboard_task.abort();
    relay_task.abort();
    let _ = dashboard_task.await;
    let _ = relay_task.await;
    result
}
