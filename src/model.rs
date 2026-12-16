use crate::timeouts::IO;
use serde::{Serialize, Serializer};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// A stream key, ingest key, or dashboard token. `Debug` and `Display` never
/// show the value. Drop zeroes the bytes.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Hash both sides, then compare the equal-length digests.
    pub(crate) fn matches(&self, got: &str) -> bool {
        digest_eq(self.0.as_bytes(), got.as_bytes())
    }
}

fn digest_eq(expected: &[u8], got: &[u8]) -> bool {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    let left = Sha256::digest(expected);
    let right = Sha256::digest(got);
    bool::from(left.as_slice().ct_eq(right.as_slice()))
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

/// A destination URL or name that cannot be saved or dialed.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("Server must start with rtmp:// or rtmps://.")]
    Scheme,
    #[error("The server URL needs an application name.")]
    NeedApp,
    #[error("The destination URL needs an application name and a stream key.")]
    NeedAppAndKey,
    #[error("Remove the user:password@ part from the server URL. Put the key in Stream key.")]
    Userinfo,
    #[error("Put the server in Server and the key in Stream key.")]
    KeyInUrl,
    #[error("The server URL has a space or a control character.")]
    Garbage,
    #[error("The server URL needs a host.")]
    NeedHost,
    #[error("The server URL has a bad host.")]
    BadHost,
    #[error("The server URL has a bad port.")]
    BadPort,
    #[error("destination name is empty")]
    EmptyName,
    #[error("destination name has control characters")]
    NameControl,
    #[error("stream key is empty")]
    EmptyKey,
    #[error("missing --dest or STREAMBOT_DEST")]
    MissingDest,
    #[error("Use a destination name made of letters, digits, '-' or '_'.")]
    BadDestName,
    #[error("Set {var} to the stream key for {name}.")]
    MissingKey { var: String, name: String },
}

/// DNS failure for a destination host. The host is not a stream key.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("Can't find {0}. Check the server URL.")]
    Dns(String),
}

/// Who is allowed to push into the fan-out. One of these is active at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SourceKind {
    Rtmp,
    Browser,
}

/// Id of a destination saved in the store.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct StoredId(u64);

impl StoredId {
    pub fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for StoredId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Id of a destination passed with `--dest` or `STREAMBOT_DEST`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct CliId(u64);

impl CliId {
    pub(crate) fn new(raw: u64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for CliId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cli-{}", self.0)
    }
}

/// Key for one destination on the status board.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum DestId {
    Stored(StoredId),
    Cli(CliId),
}

impl DestId {
    pub(crate) fn stored(raw: u64) -> Self {
        Self::Stored(StoredId::new(raw))
    }

    pub(crate) fn cli(raw: u64) -> Self {
        Self::Cli(CliId::new(raw))
    }

    pub(crate) fn as_stored(self) -> Option<StoredId> {
        match self {
            Self::Stored(id) => Some(id),
            Self::Cli(_) => None,
        }
    }

    pub(crate) fn as_cli(self) -> Option<CliId> {
        match self {
            Self::Cli(id) => Some(id),
            Self::Stored(_) => None,
        }
    }

    /// `1` is a saved id. `cli-1` is a command-line id.
    pub(crate) fn parse_api(raw: &str) -> Result<Self, ()> {
        if let Some(rest) = raw.strip_prefix("cli-") {
            return Ok(Self::cli(parse_api_number(rest)?));
        }
        Ok(Self::stored(parse_api_number(raw)?))
    }
}

fn parse_api_number(raw: &str) -> Result<u64, ()> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    raw.parse().map_err(|_| ())
}

impl Serialize for DestId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Stored(id) => serializer.serialize_u64(id.raw()),
            Self::Cli(id) => serializer.serialize_str(&id.to_string()),
        }
    }
}

/// `rtmp://` or `rtmps://` server URL. The stream key is never part of this value.
///
/// Built only by [`PublishUrl::parse`]. Display is `scheme://host[:port]/app`
/// with the port filled in and no userinfo.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PublishUrl {
    scheme: Scheme,
    host: String,
    port: u16,
    app: String,
    canonical: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Rtmp,
    Rtmps,
}

impl Scheme {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rtmp => "rtmp",
            Self::Rtmps => "rtmps",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Rtmp => 1935,
            Self::Rtmps => 443,
        }
    }
}

impl PublishUrl {
    pub(crate) fn parse(raw: &str) -> Result<Self, ParseError> {
        reject_url_garbage(raw)?;
        let raw = raw.trim();
        let raw = raw.split_once('?').map(|(url, _)| url).unwrap_or(raw);
        let (scheme, rest) = split_scheme(raw).ok_or(ParseError::Scheme)?;
        let (authority, path) = rest.split_once('/').ok_or(ParseError::NeedApp)?;
        if authority.contains('@') {
            return Err(ParseError::Userinfo);
        }
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        let Some(app) = parts.next() else {
            return Err(ParseError::NeedApp);
        };
        if parts.next().is_some() {
            return Err(ParseError::KeyInUrl);
        }
        let (host, port) = parse_authority(authority, scheme.default_port())?;
        Ok(Self::from_parts(scheme, host, port, app.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.canonical
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn app(&self) -> &str {
        &self.app
    }

    pub(crate) fn tls(&self) -> bool {
        self.scheme == Scheme::Rtmps
    }

    fn from_parts(scheme: Scheme, host: String, port: u16, app: String) -> Self {
        let shown = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let canonical = format!("{}://{shown}:{port}/{app}", scheme.as_str());
        Self {
            scheme,
            host,
            port,
            app,
            canonical,
        }
    }
}

impl fmt::Display for PublishUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for PublishUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where one ingest is relayed. The URL is a [`PublishUrl`] and does not include the key.
#[derive(Clone, PartialEq, Eq)]
pub struct Destination {
    id: DestId,
    name: String,
    url: PublishUrl,
    key: Secret,
    enabled: bool,
}

impl fmt::Debug for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Destination")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &self.url())
            .field("key", &self.key)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Destination {
    pub(crate) fn try_new(
        id: DestId,
        name: &str,
        url: PublishUrl,
        key: Secret,
        enabled: bool,
    ) -> Result<Self, ParseError> {
        let name = clean_name(name)?;
        if key.expose().is_empty() {
            return Err(ParseError::EmptyKey);
        }
        Ok(Self {
            id,
            name,
            url,
            key,
            enabled,
        })
    }

    fn with_id(self, id: DestId, name: &str) -> Result<Self, ParseError> {
        Self::try_new(id, name, self.url, self.key, self.enabled)
    }

    pub(crate) fn id(&self) -> DestId {
        self.id
    }

    pub fn stored_id(&self) -> Option<StoredId> {
        self.id.as_stored()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn key(&self) -> &Secret {
        &self.key
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub(crate) fn set_key(&mut self, key: Secret) -> Result<(), ParseError> {
        if key.expose().is_empty() {
            return Err(ParseError::EmptyKey);
        }
        self.key = key;
        Ok(())
    }

    pub fn app(&self) -> &str {
        self.url.app()
    }

    pub(crate) fn host(&self) -> &str {
        self.url.host()
    }

    pub(crate) fn tls(&self) -> bool {
        self.url.tls()
    }

    pub(crate) async fn resolve(&self) -> Result<SocketAddr, ResolveError> {
        let host = self.host().to_string();
        let query = host.clone();
        let port = self.url.port();
        let looked_up = tokio::time::timeout(IO, async move {
            let mut addrs = tokio::net::lookup_host((query.as_str(), port)).await?;
            Ok::<Option<SocketAddr>, std::io::Error>(addrs.next())
        })
        .await;
        match looked_up {
            Ok(Ok(Some(addr))) => Ok(addr),
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => Err(ResolveError::Dns(host)),
        }
    }
}

/// One destination's phase. The API serializes the variant name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Disabled,
    WaitingForSource,
    Connecting,
    Live { bitrate: u64 },
    Backoff { attempt: u32, last_error: String },
}

impl Phase {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::WaitingForSource => "waiting_for_source",
            Self::Connecting => "connecting",
            Self::Live { .. } => "live",
            Self::Backoff { .. } => "backoff",
        }
    }

    pub(crate) fn begin(self) -> Result<Self, Self> {
        match self {
            Self::Disabled | Self::WaitingForSource | Self::Backoff { .. } | Self::Connecting => {
                Ok(Self::Connecting)
            }
            other => Err(other),
        }
    }

    pub(crate) fn live(self, bitrate: u64) -> Result<Self, Self> {
        match self {
            Self::Connecting | Self::Live { .. } => Ok(Self::Live { bitrate }),
            other => Err(other),
        }
    }

    pub(crate) fn fail(self, attempt: u32, error: impl Into<String>) -> Result<Self, Self> {
        match self {
            Self::Connecting | Self::Live { .. } | Self::Backoff { .. } => Ok(Self::Backoff {
                attempt,
                last_error: error.into(),
            }),
            Self::Disabled | Self::WaitingForSource => Err(self),
        }
    }

    /// The ingest publish ended without a destination error.
    pub(crate) fn publish_ended(self) -> Result<Self, Self> {
        match self {
            Self::Live { .. } | Self::Connecting => Ok(Self::Connecting),
            other => Err(other),
        }
    }

    pub(crate) fn disable(self) -> Self {
        Self::Disabled
    }
}

impl Serialize for Phase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("disabled"),
            Self::WaitingForSource => f.write_str("waiting_for_source"),
            Self::Connecting => f.write_str("connecting"),
            Self::Live { bitrate } => write!(f, "live bitrate={bitrate}"),
            Self::Backoff {
                attempt,
                last_error,
            } => write!(f, "backoff attempt={attempt} error={last_error}"),
        }
    }
}

/// Parse CLI destinations.
///
/// `name=rtmp://host/app` reads the key from `key_for`. The lookup name is
/// `STREAMBOT_DEST`, `_`, the name in uppercase, `_KEY`. A bare
/// `rtmp://` or `rtmps://` URL still carries the key in the value.
pub(crate) fn parse_destinations<'a>(
    raws: impl IntoIterator<Item = &'a str>,
    mut key_for: impl FnMut(&str) -> Option<String>,
) -> Result<Vec<Destination>, ParseError> {
    let mut destinations = Vec::new();
    let mut legacy = false;
    for raw in raws {
        let n = destinations.len() as u64 + 1;
        let id = DestId::cli(n);
        let destination = if let Some((name, server)) = split_named(raw) {
            let url = PublishUrl::parse(server)?;
            let var = dest_key_var(name)?;
            let key = key_for(&var).ok_or_else(|| ParseError::MissingKey {
                var,
                name: name.to_string(),
            })?;
            Destination::try_new(id, name, url, Secret::new(key), true)?
        } else {
            legacy = true;
            parse_destination(raw)?.with_id(id, &format!("dest-{n}"))?
        };
        destinations.push(destination);
    }
    if destinations.is_empty() {
        return Err(ParseError::MissingDest);
    }
    if legacy {
        warn_legacy_dest_key();
    }
    Ok(destinations)
}

/// `rtmp://` or `rtmps://` `host[:port]/app/key`. The first path segment is the app.
pub(crate) fn parse_destination(raw: &str) -> Result<Destination, ParseError> {
    let (url, key) = split_keyed_url(raw)?;
    Destination::try_new(DestId::cli(1), "primary", url, Secret::new(key), true)
}

fn split_named(raw: &str) -> Option<(&str, &str)> {
    let raw = raw.trim();
    let (name, rest) = raw.split_once('=')?;
    let name = name.trim();
    let rest = rest.trim();
    if name.is_empty() || name.contains("://") {
        return None;
    }
    if rest.starts_with("rtmp://") || rest.starts_with("rtmps://") {
        Some((name, rest))
    } else {
        None
    }
}

fn dest_key_var(name: &str) -> Result<String, ParseError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(ParseError::BadDestName);
    }
    let mut var = String::from("STREAMBOT_DEST");
    var.push('_');
    for ch in name.chars() {
        if ch == '-' {
            var.push('_');
        } else {
            var.push(ch.to_ascii_uppercase());
        }
    }
    var.push('_');
    var.push_str("KEY");
    Ok(var)
}

fn warn_legacy_dest_key() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "streambot: a destination URL includes the stream key, which other local users can read. Use --dest name=url and put the key in the environment."
    );
}

fn split_keyed_url(raw: &str) -> Result<(PublishUrl, String), ParseError> {
    reject_url_garbage(raw)?;
    let raw = raw.trim();
    let raw = raw.split_once('?').map(|(url, _)| url).unwrap_or(raw);
    let (scheme, rest) = split_scheme(raw).ok_or(ParseError::Scheme)?;
    let (authority, path) = rest.split_once('/').ok_or(ParseError::NeedAppAndKey)?;
    if authority.contains('@') {
        return Err(ParseError::Userinfo);
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() < 2 {
        return Err(ParseError::NeedAppAndKey);
    }
    let server = format!("{}://{authority}/{}", scheme.as_str(), parts[0]);
    let url = PublishUrl::parse(&server)?;
    Ok((url, parts[1..].join("/")))
}

fn split_scheme(url: &str) -> Option<(Scheme, &str)> {
    if let Some(rest) = url.strip_prefix("rtmps://") {
        Some((Scheme::Rtmps, rest))
    } else if let Some(rest) = url.strip_prefix("rtmp://") {
        Some((Scheme::Rtmp, rest))
    } else {
        None
    }
}

fn reject_url_garbage(raw: &str) -> Result<(), ParseError> {
    if raw.chars().any(|ch| ch.is_control()) || raw.trim().chars().any(|ch| ch.is_whitespace()) {
        return Err(ParseError::Garbage);
    }
    Ok(())
}

fn clean_name(name: &str) -> Result<String, ParseError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ParseError::EmptyName);
    }
    if name.chars().any(|ch| ch.is_control()) {
        return Err(ParseError::NameControl);
    }
    Ok(name.to_string())
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16), ParseError> {
    if authority.is_empty() {
        return Err(ParseError::NeedHost);
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = if let Some((host, port)) = rest.split_once("]:") {
            let port = port.parse::<u16>().map_err(|_| ParseError::BadPort)?;
            (host, port)
        } else if let Some(host) = rest.strip_suffix(']') {
            (host, default_port)
        } else {
            return Err(ParseError::BadHost);
        };
        if host.is_empty() {
            return Err(ParseError::NeedHost);
        }
        return Ok((host.to_string(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(ParseError::BadPort);
        }
        if host.is_empty() || host.contains(':') {
            return Err(ParseError::NeedHost);
        }
        let port = port.parse::<u16>().map_err(|_| ParseError::BadPort)?;
        return Ok((host.to_string(), port));
    }
    Ok((authority.to_string(), default_port))
}

/// `rtmp://` or `rtmps://` `host[:port]/app`, with the port filled in and no stream key.
pub(crate) fn normalize_publish_url(raw: &str) -> Result<String, ParseError> {
    Ok(PublishUrl::parse(raw)?.as_str().to_string())
}

/// Hide userinfo and everything after the app segment of an RTMP url.
/// A url that already stops at the app is unchanged. Query strings are dropped.
pub(crate) fn redact_stream_url(raw: &str) -> String {
    let cleaned = scrub_userinfo(raw);
    let base = cleaned
        .split_once('?')
        .map(|(url, _)| url)
        .unwrap_or(cleaned.as_str());
    let Some((scheme, rest)) = split_scheme(base) else {
        return base.to_string();
    };
    let scheme = scheme.as_str();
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

pub(crate) fn scrub_userinfo(text: &str) -> String {
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    loop {
        let Some(start) = find_rtmp_scheme(rest) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let scheme_len = if rest[start..].starts_with("rtmps://") {
            "rtmps://".len()
        } else {
            "rtmp://".len()
        };
        out.push_str(&rest[start..start + scheme_len]);
        let tail = &rest[start + scheme_len..];
        let auth_end = tail
            .find(['/', '?', ' ', '\t', '\r', '\n'])
            .unwrap_or(tail.len());
        let auth = &tail[..auth_end];
        if let Some(at) = auth.find('@') {
            out.push_str(&auth[at + 1..]);
        } else {
            out.push_str(auth);
        }
        rest = &tail[auth_end..];
    }
    out
}

fn find_rtmp_scheme(text: &str) -> Option<usize> {
    let mut offset = 0;
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with("rtmps://") || rest.starts_with("rtmp://") {
            return Some(offset);
        }
        let ch = rest.chars().next()?;
        offset += ch.len_utf8();
        rest = &rest[ch.len_utf8()..];
    }
    None
}

pub(crate) fn scrub(text: &str, secret: &Secret) -> String {
    let text = scrub_userinfo(text);
    let key = secret.expose();
    if key.is_empty() {
        text
    } else {
        text.replace(key, "[redacted]")
    }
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
        assert!(secret.matches("super-secret-key"));
        assert!(!secret.matches("super-secret-kez"));
        assert!(!secret.matches("super-secret-key-extra"));
        assert!(!secret.matches("super-secret-ke"));
        assert!(!secret.matches(""));
    }

    #[test]
    fn secret_and_dashboard_token_zeroize_their_bytes() {
        fn cleared(value: &str) {
            let mut secret = Secret::new(value);
            let ptr = secret.expose().as_ptr();
            let len = secret.expose().len();
            secret.zeroize();
            assert_eq!(secret.expose(), "");
            assert_eq!(secret.to_string(), "[redacted]");
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
            assert!(
                bytes.iter().all(|byte| *byte == 0),
                "{value} was not zeroed"
            );
        }
        cleared("super-secret-key");
        cleared("dashboard-token-from-flag");
    }

    #[test]
    fn destination_splits_app_and_key() {
        let dest = parse_destination("rtmp://127.0.0.1:1936/live/nested/topsecret").unwrap();
        assert_eq!(dest.url(), "rtmp://127.0.0.1:1936/live");
        assert_eq!(dest.app(), "live");
        assert_eq!(dest.key().expose(), "nested/topsecret");
        assert!(dest.enabled());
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
        assert_eq!(
            normalize_publish_url("https://example.com/live")
                .unwrap_err()
                .to_string(),
            "Server must start with rtmp:// or rtmps://."
        );
        let keyed = normalize_publish_url("rtmps://live.example/app/topsecret")
            .unwrap_err()
            .to_string();
        assert_eq!(keyed, "Put the server in Server and the key in Stream key.");
        assert!(!keyed.contains("topsecret"));
        let tls = Destination::try_new(
            DestId::stored(1),
            "edge",
            PublishUrl::parse("rtmps://live.example/app").unwrap(),
            Secret::new("topsecret"),
            true,
        )
        .unwrap();
        assert!(tls.tls());
        assert_eq!(tls.host(), "live.example");
        assert_eq!(tls.app(), "app");
        assert!(!format!("{tls:?}").contains("topsecret"));
    }

    #[test]
    fn destination_list_numbers_each_entry() {
        let dests = parse_destinations(
            ["rtmp://127.0.0.1:1/live/one", "rtmp://127.0.0.1:2/live/two"],
            |_| None,
        )
        .unwrap();
        assert_eq!(dests.len(), 2);
        assert_eq!(dests[0].id(), DestId::cli(1));
        assert_eq!(dests[0].name(), "dest-1");
        assert_eq!(dests[0].key().expose(), "one");
        assert_eq!(dests[1].id(), DestId::cli(2));
        assert_eq!(dests[1].url(), "rtmp://127.0.0.1:2/live");
        assert!(parse_destinations(std::iter::empty(), |_| None).is_err());
        assert!(dests[0].stored_id().is_none());
    }

    #[test]
    fn stored_and_cli_ids_serialize_as_different_json() {
        let stored = DestId::stored(1);
        let cli = DestId::cli(1);
        assert_ne!(stored, cli);
        assert_eq!(stored.as_stored().unwrap().raw(), 1);
        assert!(cli.as_stored().is_none());
        assert_eq!(serde_json::to_string(&stored).unwrap(), "1");
        assert_eq!(serde_json::to_string(&cli).unwrap(), "\"cli-1\"");
        assert_eq!(DestId::parse_api("1").unwrap(), stored);
        assert_eq!(DestId::parse_api("cli-1").unwrap(), cli);
        assert!(DestId::parse_api("cli-").is_err());
        assert!(DestId::parse_api("nope").is_err());
    }

    #[test]
    fn destination_defaults_port_for_rtmp_and_rtmps() {
        let dest = parse_destination("rtmp://localhost/live/key").unwrap();
        assert_eq!(dest.url(), "rtmp://localhost:1935/live");
        let secure = parse_destination("rtmps://localhost/live/key").unwrap();
        assert_eq!(secure.url(), "rtmps://localhost:443/live");
        assert!(secure.tls());
        assert!(parse_destination("rtmp://localhost/live").is_err());
    }

    #[test]
    fn publish_url_rejects_userinfo_whitespace_and_bad_schemes() {
        let accepted = [
            ("rtmp://live.example/app", "rtmp://live.example:1935/app"),
            ("rtmps://live.example/app", "rtmps://live.example:443/app"),
            (
                "rtmp://live.example:1936/live",
                "rtmp://live.example:1936/live",
            ),
            ("rtmp://[::1]/app", "rtmp://[::1]:1935/app"),
            ("rtmps://[::1]:8443/app", "rtmps://[::1]:8443/app"),
            (
                "  rtmp://live.example/app  ",
                "rtmp://live.example:1935/app",
            ),
            (
                "rtmp://live.example/app?token=s3cret",
                "rtmp://live.example:1935/app",
            ),
        ];
        for (raw, want) in accepted {
            let url = PublishUrl::parse(raw).unwrap();
            assert_eq!(url.as_str(), want, "{raw}");
            assert!(!url.as_str().contains("s3cret"), "{raw}");
            assert!(!format!("{url:?}").contains("s3cret"), "{raw}");
        }
        let rejected = [
            (
                "rtmp://user:s3cret@live.example/app",
                "Remove the user:password@ part",
                "s3cret",
            ),
            (
                "rtmp://user@live.example/app",
                "Remove the user:password@ part",
                "user@",
            ),
            ("rtmp:///app", "needs a host", ""),
            ("rtmp://:1935/app", "needs a host", ""),
            ("https://example.com/live", "rtmp:// or rtmps://", ""),
            (
                "rtmp://live.example/app/s3cret",
                "Put the server in Server",
                "s3cret",
            ),
            (
                "rtmp://live.example/my app",
                "space or a control character",
                "",
            ),
            (
                "rtmp://live.example/app\n",
                "space or a control character",
                "",
            ),
            ("ftp://live.example/app", "rtmp:// or rtmps://", ""),
        ];
        for (raw, needle, secret) in rejected {
            let err = PublishUrl::parse(raw).unwrap_err().to_string();
            assert!(err.contains(needle), "{raw} -> {err}");
            if !secret.is_empty() {
                assert!(!err.contains(secret), "{err}");
            }
        }
        let raw = "rtmp://user:s3cret@cdn.example/live/topsecret blew up";
        let got = scrub(raw, &Secret::new("topsecret"));
        assert!(!got.contains("s3cret"), "{got}");
        assert!(!got.contains("topsecret"), "{got}");
        assert!(!got.contains("user:"), "{got}");
        let redacted = redact_stream_url("rtmp://user:s3cret@127.0.0.1/live/topsecret");
        assert!(!redacted.contains("s3cret"), "{redacted}");
        assert!(!redacted.contains("topsecret"), "{redacted}");
        assert!(redacted.contains("[redacted]"), "{redacted}");
    }

    #[test]
    fn named_cli_destination_reads_the_key_from_the_lookup() {
        let dests = parse_destinations(
            [
                "twitch=rtmps://live.example/app",
                "rtmp://127.0.0.1/live/old",
            ],
            |var| {
                if var.contains("TWITCH") {
                    Some("a,b".into())
                } else {
                    None
                }
            },
        )
        .unwrap();
        assert_eq!(dests[0].name(), "twitch");
        assert_eq!(dests[0].url(), "rtmps://live.example:443/app");
        assert_eq!(dests[0].key().expose(), "a,b");
        assert_eq!(dests[1].name(), "dest-2");
        assert_eq!(dests[1].key().expose(), "old");
        let missing = parse_destinations(["edge=rtmp://127.0.0.1/live"], |_| None)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("EDGE"), "{missing}");
        assert!(!missing.contains("rtmp://"), "{missing}");
        let userinfo = parse_destination("rtmp://user:s3cret@127.0.0.1/live/key")
            .unwrap_err()
            .to_string();
        assert!(userinfo.contains("user:password@"), "{userinfo}");
        assert!(!userinfo.contains("s3cret"), "{userinfo}");
    }

    #[test]
    fn connection_state_rejects_illegal_edges() {
        let disabled = Phase::Disabled;
        assert!(matches!(disabled.clone().begin(), Ok(Phase::Connecting)));
        assert!(disabled.clone().live(1).is_err());
        assert!(disabled.fail(1, "nope").is_err());

        let connecting = Phase::Connecting;
        let live = connecting.clone().live(128).unwrap();
        assert_eq!(live, Phase::Live { bitrate: 128 });
        let updated = live.clone().live(256).unwrap();
        assert_eq!(updated.bitrate(), Some(256));
        let backoff = live.fail(2, "reset by peer").unwrap();
        assert_eq!(
            backoff,
            Phase::Backoff {
                attempt: 2,
                last_error: "reset by peer".into(),
            }
        );
        assert!(matches!(backoff.begin(), Ok(Phase::Connecting)));
        assert!(connecting
            .fail(1, "refused")
            .unwrap()
            .publish_ended()
            .is_err());
    }

    impl Phase {
        fn bitrate(&self) -> Option<u64> {
            match self {
                Self::Live { bitrate } => Some(*bitrate),
                _ => None,
            }
        }
    }
}
