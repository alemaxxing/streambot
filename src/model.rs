use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

/// A stream key or other credential. `Debug` and `Display` never show the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Where one ingest is relayed. `url` is `rtmp://host:port/app` and does not include the key.
#[derive(Clone, PartialEq, Eq)]
pub struct Destination {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub key: Secret,
    pub enabled: bool,
}

impl fmt::Debug for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Destination")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &redact_stream_url(&self.url))
            .field("key", &self.key)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Destination {
    pub fn app(&self) -> &str {
        let Some((_, rest)) = split_scheme(&self.url) else {
            return "";
        };
        rest.split_once('/').map(|(_, app)| app).unwrap_or("")
    }

    pub(crate) fn host(&self) -> Result<String, String> {
        host_port(&self.url).map(|(host, _)| host)
    }

    pub(crate) fn tls(&self) -> bool {
        self.url.starts_with("rtmps://")
    }

    pub async fn resolve(&self) -> Result<SocketAddr, String> {
        let (host, port) = host_port(&self.url)?;
        let lookup = tokio::net::lookup_host((host.as_str(), port));
        let mut addrs = tokio::time::timeout(Duration::from_secs(10), lookup)
            .await
            .map_err(|_| format!("resolve {host} timed out"))?
            .map_err(|e| format!("resolve {host}: {e}"))?;
        addrs.next().ok_or_else(|| format!("no address for {host}"))
    }
}

/// Per-destination connection. The variants are the only legal phases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disabled,
    Connecting,
    Live { bitrate: u64 },
    Backoff { attempt: u32, last_error: String },
}

impl ConnectionState {
    pub fn begin(self) -> Result<Self, Self> {
        match self {
            Self::Disabled | Self::Backoff { .. } | Self::Connecting => Ok(Self::Connecting),
            other => Err(other),
        }
    }

    pub fn live(self, bitrate: u64) -> Result<Self, Self> {
        match self {
            Self::Connecting | Self::Live { .. } => Ok(Self::Live { bitrate }),
            other => Err(other),
        }
    }

    pub fn fail(self, attempt: u32, error: impl Into<String>) -> Result<Self, Self> {
        match self {
            Self::Connecting | Self::Live { .. } | Self::Backoff { .. } => Ok(Self::Backoff {
                attempt,
                last_error: error.into(),
            }),
            Self::Disabled => Err(self),
        }
    }

    /// The ingest publish ended without a destination error.
    pub fn publish_ended(self) -> Result<Self, Self> {
        match self {
            Self::Live { .. } | Self::Connecting => Ok(Self::Connecting),
            other => Err(other),
        }
    }

    pub fn disable(self) -> Self {
        Self::Disabled
    }
}

impl fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("disabled"),
            Self::Connecting => f.write_str("connecting"),
            Self::Live { bitrate } => write!(f, "live bitrate={bitrate}"),
            Self::Backoff {
                attempt,
                last_error,
            } => write!(f, "backoff attempt={attempt} error={last_error}"),
        }
    }
}

/// Number `raws` as `dest-1`, `dest-2`, ... in order.
pub fn parse_destinations<'a>(
    raws: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Destination>, String> {
    let mut destinations = Vec::new();
    for raw in raws {
        let mut destination = parse_destination(raw)?;
        let id = destinations.len() as u64 + 1;
        destination.id = id;
        destination.name = format!("dest-{id}");
        destinations.push(destination);
    }
    if destinations.is_empty() {
        return Err("missing --dest or STREAMBOT_DEST".into());
    }
    Ok(destinations)
}

/// `rtmp://host[:port]/app/key`. The first path segment is the app; the rest is the key.
pub fn parse_destination(raw: &str) -> Result<Destination, String> {
    let raw = raw.trim();
    let raw = raw.split_once('?').map(|(url, _)| url).unwrap_or(raw);
    let rest = raw
        .strip_prefix("rtmp://")
        .ok_or("destination must be rtmp://host[:port]/app/key")?;
    let (authority, path) = rest
        .split_once('/')
        .ok_or("destination needs an app and stream key")?;
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() < 2 {
        return Err("destination needs an app and stream key".into());
    }
    let app = parts[0];
    let key = parts[1..].join("/");
    if key.is_empty() {
        return Err("destination needs a stream key".into());
    }
    let (host, port) = host_port_authority(authority, 1935)?;
    Ok(Destination {
        id: 1,
        name: "primary".into(),
        url: format!("rtmp://{host}:{port}/{app}"),
        key: Secret::new(key),
        enabled: true,
    })
}

fn split_scheme(url: &str) -> Option<(&'static str, &str)> {
    if let Some(rest) = url.strip_prefix("rtmps://") {
        Some(("rtmps", rest))
    } else if let Some(rest) = url.strip_prefix("rtmp://") {
        Some(("rtmp", rest))
    } else {
        None
    }
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "rtmps" {
        443
    } else {
        1935
    }
}

fn host_port(url: &str) -> Result<(String, u16), String> {
    let (scheme, rest) = split_scheme(url)
        .ok_or_else(|| format!("bad destination url {}", redact_stream_url(url)))?;
    let authority = rest.split('/').next().unwrap_or("");
    host_port_authority(authority, default_port(scheme))
}

/// `rtmp://` or `rtmps://` `host[:port]/app`, with the port filled in and no stream key.
pub(crate) fn normalize_publish_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let raw = raw.split_once('?').map(|(url, _)| url).unwrap_or(raw);
    let (scheme, rest) =
        split_scheme(raw).ok_or("destination url must be rtmp:// or rtmps://host[:port]/app")?;
    let (authority, path) = rest
        .split_once('/')
        .ok_or("destination url must be rtmp:// or rtmps://host[:port]/app")?;
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() != 1 {
        return Err(
            "destination url must be rtmp:// or rtmps://host[:port]/app; pass the stream key separately"
                .into(),
        );
    }
    let (host, port) = host_port_authority(authority, default_port(scheme))?;
    Ok(format!("{scheme}://{host}:{port}/{}", parts[0]))
}

/// Hide everything after the app segment of an RTMP url. A url that already
/// stops at the app is unchanged. Query strings are dropped.
pub(crate) fn redact_stream_url(raw: &str) -> String {
    let base = raw.split_once('?').map(|(url, _)| url).unwrap_or(raw);
    let Some((scheme, rest)) = split_scheme(base) else {
        return base.to_string();
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return format!("{scheme}://{rest}");
    };
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let Some(app) = parts.next() else {
        return format!("{scheme}://{authority}");
    };
    if parts.next().is_none() {
        format!("{scheme}://{authority}/{app}")
    } else {
        format!("{scheme}://{authority}/{app}/[redacted]")
    }
}

pub(crate) fn scrub(text: &str, secret: &Secret) -> String {
    let key = secret.expose();
    if key.is_empty() {
        text.to_string()
    } else {
        text.replace(key, "[redacted]")
    }
}

fn host_port_authority(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if authority.is_empty() {
        return Err("destination is missing a host".into());
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest
            .split_once("]:")
            .ok_or("bad bracketed destination host")?;
        let port = port
            .parse::<u16>()
            .map_err(|_| "bad destination port".to_string())?;
        return Ok((host.to_string(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            let port = port
                .parse::<u16>()
                .map_err(|_| "bad destination port".to_string())?;
            return Ok((host.to_string(), port));
        }
    }
    Ok((authority.to_string(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_redacts_debug_and_display() {
        let secret = Secret::new("super-secret-key");
        let rendered = format!("{secret:?} {secret}");
        assert!(!rendered.contains("super-secret-key"));
        assert!(rendered.contains("[redacted]"));
        assert_eq!(secret.expose(), "super-secret-key");
    }

    #[test]
    fn destination_splits_app_and_key() {
        let dest = parse_destination("rtmp://127.0.0.1:1936/live/nested/topsecret").unwrap();
        assert_eq!(dest.url, "rtmp://127.0.0.1:1936/live");
        assert_eq!(dest.app(), "live");
        assert_eq!(dest.key.expose(), "nested/topsecret");
        assert!(dest.enabled);
        let rendered = format!("{dest:?}");
        assert!(!rendered.contains("topsecret"));
        assert!(rendered.contains("[redacted]"));
        assert_eq!(
            redact_stream_url("rtmp://127.0.0.1:1936/live/nested/topsecret"),
            "rtmp://127.0.0.1:1936/live/[redacted]"
        );
        assert_eq!(
            redact_stream_url("rtmp://127.0.0.1:1936/live"),
            "rtmp://127.0.0.1:1936/live"
        );
        assert!(
            !redact_stream_url("rtmp://127.0.0.1/live/topsecret?token=topsecret")
                .contains("topsecret")
        );
        assert_eq!(
            redact_stream_url("rtmps://live.example/app/topsecret"),
            "rtmps://live.example/app/[redacted]"
        );
        assert_eq!(
            normalize_publish_url("rtmps://live.example/app").unwrap(),
            "rtmps://live.example:443/app"
        );
        assert!(normalize_publish_url("rtmps://live.example/app/topsecret").is_err());
        let tls = Destination {
            id: 1,
            name: "edge".into(),
            url: normalize_publish_url("rtmps://live.example/app").unwrap(),
            key: Secret::new("topsecret"),
            enabled: true,
        };
        assert!(tls.tls());
        assert_eq!(tls.host().unwrap(), "live.example");
        assert_eq!(tls.app(), "app");
    }

    #[test]
    fn destination_list_numbers_each_entry() {
        let dests =
            parse_destinations(["rtmp://127.0.0.1:1/live/one", "rtmp://127.0.0.1:2/live/two"])
                .unwrap();
        assert_eq!(dests.len(), 2);
        assert_eq!(dests[0].id, 1);
        assert_eq!(dests[0].name, "dest-1");
        assert_eq!(dests[0].key.expose(), "one");
        assert_eq!(dests[1].id, 2);
        assert_eq!(dests[1].url, "rtmp://127.0.0.1:2/live");
        assert!(parse_destinations(std::iter::empty()).is_err());
    }

    #[test]
    fn destination_defaults_port_and_rejects_rtmps() {
        let dest = parse_destination("rtmp://localhost/live/key").unwrap();
        assert_eq!(dest.url, "rtmp://localhost:1935/live");
        assert!(parse_destination("rtmps://localhost/live/key").is_err());
        assert!(parse_destination("rtmp://localhost/live").is_err());
    }

    #[test]
    fn connection_state_rejects_illegal_edges() {
        let disabled = ConnectionState::Disabled;
        assert!(matches!(
            disabled.clone().begin(),
            Ok(ConnectionState::Connecting)
        ));
        assert!(disabled.clone().live(1).is_err());
        assert!(disabled.fail(1, "nope").is_err());

        let connecting = ConnectionState::Connecting;
        let live = connecting.clone().live(128).unwrap();
        assert_eq!(live, ConnectionState::Live { bitrate: 128 });
        let updated = live.clone().live(256).unwrap();
        assert_eq!(updated.bitrate(), Some(256));
        let backoff = live.fail(2, "reset by peer").unwrap();
        assert_eq!(
            backoff,
            ConnectionState::Backoff {
                attempt: 2,
                last_error: "reset by peer".into(),
            }
        );
        assert!(matches!(backoff.begin(), Ok(ConnectionState::Connecting)));
        assert!(connecting
            .fail(1, "refused")
            .unwrap()
            .publish_ended()
            .is_err());
    }

    impl ConnectionState {
        fn bitrate(&self) -> Option<u64> {
            match self {
                Self::Live { bitrate } => Some(*bitrate),
                _ => None,
            }
        }
    }
}
