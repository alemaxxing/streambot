mod ingest;
mod model;
mod relay;
mod rtmp;
mod session;
mod store;

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

pub use model::{parse_destinations, Destination, Secret};
pub use store::{default_data_dir, Store};

/// Run ingest and the relay until ingest stops.
///
/// `store` is the saved destination set. `ephemeral` is this process's
/// `--dest` / `STREAMBOT_DEST` list and is not written to the store.
/// Store changes start and stop individual destination tasks while ingest
/// stays up.
pub async fn run(
    listen: SocketAddr,
    store: Arc<Store>,
    ephemeral: Vec<Destination>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel(4);
    let relay = tokio::spawn(async move { relay::run(store, ephemeral, rx).await });
    let result = ingest::serve(listen, tx).await;
    let _ = relay.await;
    result
}
