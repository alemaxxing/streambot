//! Deadlines for waits that would otherwise block until the peer closes.
//! Every one of these lives here so a call site cannot pick a different number.

use std::time::Duration;

/// DNS, TCP connect, the RTMP handshake, and a destination's reply to connect or publish.
pub(crate) const IO: Duration = Duration::from_secs(10);

/// TLS handshake after TCP is up. A host that accepts and never answers errors here.
pub(crate) const TLS: Duration = Duration::from_secs(10);

/// Ingest read before the publisher starts. An accepted socket that never publishes is closed.
pub(crate) const INGEST_PRE_PUBLISH_IDLE: Duration = Duration::from_secs(10);

/// Ingest read after publish. No bytes for this long drops the session and releases the Claim.
pub(crate) const INGEST_READ_IDLE: Duration = Duration::from_secs(10);

/// Accepted sockets that have not published yet. Further accepts are closed.
pub(crate) const PENDING_ACCEPTS: usize = 8;

/// How long a destination waits for a video keyframe. Longer than two 2s GOPs.
pub(crate) const KEYFRAME: Duration = Duration::from_secs(10);

/// `write_all` while the RTMP session is still opening.
pub(crate) const WRITE: Duration = Duration::from_secs(5);

/// No write progress on a live destination, including a message with `pos == 0`.
///
/// `a_paused_reader_resumes_on_a_keyframe_without_reconnect` holds the reader
/// for 8s and must stay connected, so this is longer than that pause.
pub(crate) const WRITE_STALL: Duration = Duration::from_secs(15);

pub(crate) fn keyframe_error() -> String {
    format!(
        "No keyframe from the source in {}s. Set OBS keyframe interval to 2s.",
        KEYFRAME.as_secs()
    )
}
