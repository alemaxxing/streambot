use crate::model::{redact_stream_url, DestId, Destination, Secret, StoredId};
use crate::presets;
use crate::status::{Board, RelaySwitch, Snapshot};
use crate::store::Store;
use crate::whip::{WhipError, WhipHub};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
struct AppState {
    store: Arc<Store>,
    board: Arc<Board>,
    relay: Arc<RelaySwitch>,
    token: Option<Secret>,
    whip: Arc<WhipHub>,
    listen: ListenInfo,
    hosts: HostAllow,
    ephemeral: Vec<Destination>,
}

/// Ingest address the dashboard tells OBS to paste.
///
/// `secret` is set only when an ingest key is configured. Status and the
/// event stream omit that value. [`ListenInfo::reveal`] returns it for a
/// loopback peer.
#[derive(Clone)]
pub(crate) struct ListenInfo {
    host: String,
    port: u16,
    url: String,
    key_required: bool,
    public_key: String,
    secret: Option<Secret>,
}

impl ListenInfo {
    pub(crate) fn from_bound(addr: SocketAddr, secret: Option<Secret>) -> Self {
        let host = paste_host(addr.ip());
        let port = addr.port();
        let url = paste_url(&host, port);
        let key_required = secret.as_ref().is_some_and(|key| !key.expose().is_empty());
        Self {
            host,
            port,
            url,
            key_required,
            public_key: "live".into(),
            secret: if key_required { secret } else { None },
        }
    }

    fn body(&self) -> ListenBody {
        ListenBody {
            host: self.host.clone(),
            port: self.port,
            url: self.url.clone(),
            key_required: self.key_required,
            key: if self.key_required {
                None
            } else {
                Some(self.public_key.clone())
            },
        }
    }

    fn reveal(&self) -> String {
        match &self.secret {
            Some(secret) if self.key_required => secret.expose().to_string(),
            _ => self.public_key.clone(),
        }
    }
}

fn paste_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".into(),
        IpAddr::V6(ip) if ip.is_unspecified() => "127.0.0.1".into(),
        other => other.to_string(),
    }
}

fn paste_url(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("rtmp://[{host}]:{port}/live")
    } else {
        format!("rtmp://{host}:{port}/live")
    }
}

fn peer_may_see_ingest_key(peer: IpAddr) -> bool {
    peer.is_loopback()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn router(
    store: Arc<Store>,
    board: Arc<Board>,
    relay: Arc<RelaySwitch>,
    token: Option<Secret>,
    whip: Arc<WhipHub>,
    listen: ListenInfo,
    hosts: HostAllow,
    ephemeral: Vec<Destination>,
) -> Router {
    let state = AppState {
        store,
        board,
        relay,
        token,
        whip,
        listen,
        hosts,
        ephemeral,
    };
    Router::new()
        .route("/", get(index))
        .route("/area-capture.js", get(area_capture_js))
        .route("/favicon.svg", get(favicon))
        .route("/assets/{*path}", get(asset))
        .route("/api/status", get(status))
        .route("/api/events", get(events))
        .route("/api/ingest-key", get(ingest_key))
        .route("/api/presets", get(presets_index))
        .route("/api/destinations", get(list).post(add))
        .route("/api/destinations/{id}", axum::routing::delete(remove))
        .route("/api/destinations/{id}/enabled", post(set_enabled))
        .route("/api/destinations/{id}/key", post(set_key))
        .route("/api/relay", post(set_relay))
        .route("/api/whip", post(whip_offer).delete(whip_stop))
        .layer(middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

async fn gate(State(st): State<AppState>, request: Request, next: Next) -> Response {
    if !host_allowed(request.headers(), &st.hosts) {
        return unrecognized_host();
    }
    if is_write(request.method()) && cross_origin(request.headers(), &st.hosts) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                error: "cross-origin request rejected".into(),
            }),
        )
            .into_response();
    }
    if request.uri().path().starts_with("/api/") {
        if let Some(token) = st.token.as_ref() {
            if !bearer_ok(request.headers(), token) {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(ErrorBody {
                        error: "unauthorized".into(),
                    }),
                )
                    .into_response();
            }
        }
    }
    next.run(request).await
}

fn unrecognized_host() -> Response {
    (
        StatusCode::MISDIRECTED_REQUEST,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "unrecognized host",
    )
        .into_response()
}

fn is_write(method: &Method) -> bool {
    matches!(
        method,
        &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE
    )
}

fn cross_origin(headers: &HeaderMap, hosts: &HostAllow) -> bool {
    if let Some(site) = header_str(headers, "sec-fetch-site") {
        if site != "same-origin" && site != "none" {
            return true;
        }
    }
    if let Some(origin) = header_str(headers, header::ORIGIN.as_str()) {
        return !origin_allowed(origin, hosts);
    }
    false
}

fn origin_allowed(origin: &str, hosts: &HostAllow) -> bool {
    let Some((_, rest)) = origin.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    !authority.is_empty() && hosts.permits(authority)
}

fn host_allowed(headers: &HeaderMap, hosts: &HostAllow) -> bool {
    header_str(headers, header::HOST.as_str()).is_some_and(|host| hosts.permits(host))
}

/// Names the dashboard accepts in `Host`.
///
/// `localhost`, `127.0.0.1`, and `::1` match on any port, so a published
/// Docker port still opens. The bound address matches on the bound port.
/// Names from `STREAMBOT_ALLOWED_HOSTS` are added on top.
#[derive(Clone, Debug)]
pub(crate) struct HostAllow {
    port: u16,
    bound: String,
    names: Vec<String>,
    pinned: Vec<(String, u16)>,
}

pub(crate) fn validate_allowed_hosts(extra: &str) -> Result<(), String> {
    for entry in extra.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        split_configured_host(entry)?;
    }
    Ok(())
}

impl HostAllow {
    pub(crate) fn from_bound(addr: SocketAddr, extra: &str) -> Result<Self, String> {
        let mut names = Vec::new();
        let mut pinned = Vec::new();
        for entry in extra.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (host, port) = split_configured_host(entry)?;
            match port {
                Some(port) => pinned.push((host, port)),
                None => names.push(host),
            }
        }
        Ok(Self {
            port: addr.port(),
            bound: addr.ip().to_string(),
            names,
            pinned,
        })
    }

    fn permits(&self, authority: &str) -> bool {
        let authority = authority.trim();
        if authority.is_empty()
            || authority
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return false;
        }
        let lower = authority.to_ascii_lowercase();
        let (host, port) = match split_host_port(&lower) {
            Some((host, port)) => (normalize_host(host), Some(port)),
            None => (normalize_host(&lower), None),
        };
        if is_loopback_name(&host) {
            return true;
        }
        let Some(port) = port else {
            return false;
        };
        if port == self.port && (host == self.bound || self.names.iter().any(|name| name == &host))
        {
            return true;
        }
        self.pinned
            .iter()
            .any(|(name, pinned)| name == &host && *pinned == port)
    }
}

fn is_loopback_name(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn normalize_host(host: &str) -> String {
    if let Ok(ip) = host.parse::<IpAddr>() {
        ip.to_string()
    } else {
        host.to_ascii_lowercase()
    }
}

fn split_configured_host(entry: &str) -> Result<(String, Option<u16>), String> {
    if entry.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#' | '*')
    }) {
        return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
    }
    let (host, port) = if let Some(rest) = entry.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
        };
        if host.is_empty() {
            return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
        }
        let port = if after.is_empty() {
            None
        } else {
            let Some(raw) = after.strip_prefix(':') else {
                return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
            };
            Some(parse_port(raw, entry)?)
        };
        (host, port)
    } else if entry.matches(':').count() > 1 {
        return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
    } else if let Some((host, raw)) = entry.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
        }
        (host, Some(parse_port(raw, entry)?))
    } else {
        (entry, None)
    };
    let host = normalize_host(host);
    if host.is_empty() {
        return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
    }
    Ok((host, port))
}

fn parse_port(raw: &str, entry: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"));
    }
    raw.parse::<u16>()
        .map_err(|_| format!("bad STREAMBOT_ALLOWED_HOSTS {entry}"))
}

fn split_host_port(authority: &str) -> Option<(&str, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let raw = after.strip_prefix(':')?;
        if host.is_empty() || raw.is_empty() {
            return None;
        }
        let port = raw.parse().ok()?;
        Some((host, port))
    } else {
        let (host, raw) = authority.rsplit_once(':')?;
        if host.is_empty() || host.contains(':') || raw.is_empty() {
            return None;
        }
        let port = raw.parse().ok()?;
        Some((host, port))
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn bearer_ok(headers: &HeaderMap, token: &Secret) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(got) = value.strip_prefix("Bearer ") else {
        return false;
    };
    token_eq(token, got)
}

fn token_eq(expected: &Secret, got: &str) -> bool {
    expected.matches(got)
}

async fn index() -> impl IntoResponse {
    html(include_str!("dashboard.html"))
}

async fn favicon() -> impl IntoResponse {
    svg(ACTIVE_FAVICON_SVG)
}

async fn asset(Path(path): Path<String>) -> Response {
    asset_response(&path)
}

fn html(body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
}

// ACTIVE LOGO. Option 3: one block becomes three bars.
const ACTIVE_MARK_SVG: &str = include_str!("assets/logos/option-3-mark.svg");
const ACTIVE_FAVICON_SVG: &str = include_str!("assets/logos/option-3-favicon.svg");

fn asset_response(path: &str) -> Response {
    match path {
        "tokens.css" => css(include_str!("assets/tokens.css")),
        "components.css" => css(include_str!("assets/components.css")),
        "logo.svg" => svg(ACTIVE_MARK_SVG),
        "logos/option-3.svg" => svg(include_str!("assets/logos/option-3.svg")),
        "logos/option-3-mark.svg" => svg(include_str!("assets/logos/option-3-mark.svg")),
        "fonts/geist-sans-400.woff2" => font(include_bytes!("assets/fonts/geist-sans-400.woff2")),
        "fonts/geist-sans-500.woff2" => font(include_bytes!("assets/fonts/geist-sans-500.woff2")),
        "fonts/geist-sans-600.woff2" => font(include_bytes!("assets/fonts/geist-sans-600.woff2")),
        "fonts/geist-mono-400.woff2" => font(include_bytes!("assets/fonts/geist-mono-400.woff2")),
        "fonts/OFL.txt" => text(include_str!("assets/fonts/OFL.txt")),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn css(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn svg(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn font(body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        Bytes::from_static(body),
    )
        .into_response()
}

fn text(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        body,
    )
        .into_response()
}

async fn area_capture_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_str!("area-capture.js"),
    )
}

async fn status(State(st): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let snap = current(&st)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(snap)))
}

async fn ingest_key(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<impl IntoResponse, ApiError> {
    if !peer_may_see_ingest_key(peer.ip()) {
        return Err(ApiError::Forbidden(
            "ingest key is only shown on loopback".into(),
        ));
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(IngestKeyBody {
            key: st.listen.reveal(),
        }),
    ))
}

async fn list(State(st): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let destinations = st.store.list().map_err(map_store)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(DestList {
            destinations: destinations.iter().map(public_dest).collect(),
        }),
    ))
}

async fn events(
    State(st): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    let _ = current(&st)?;
    let stream = stream::unfold(
        Tick {
            state: st,
            first: true,
        },
        |mut tick| async move {
            if !tick.first {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            tick.first = false;
            let event = match current(&tick.state) {
                Ok(snap) => Event::default()
                    .json_data(&snap)
                    .unwrap_or_else(|_| Event::default().data("{}")),
                Err(err) => {
                    Event::default().data(format!("{{\"error\":{}}}", json_string(err.error())))
                }
            };
            Some((Ok(event), tick))
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

struct Tick {
    state: AppState,
    first: bool,
}

fn current(st: &AppState) -> Result<StatusBody, ApiError> {
    let mut destinations = st.store.list().map_err(map_store)?;
    destinations.extend(st.ephemeral.iter().cloned());
    Ok(StatusBody {
        snap: st.board.snapshot(&destinations),
        listen: st.listen.body(),
    })
}

fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"status failed\"".to_string())
}

async fn presets_index() -> impl IntoResponse {
    let presets = presets::all()
        .iter()
        .map(|preset| PresetBody {
            id: preset.id,
            name: preset.name,
            url: presets::normalized_url(preset).expect("preset url"),
            server_label: preset.server_label,
            key_label: preset.key_label,
        })
        .collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(PresetList { presets }),
    )
}

async fn add(
    State(st): State<AppState>,
    Json(body): Json<AddBody>,
) -> Result<(StatusCode, Json<PublicDest>), ApiError> {
    let url = match publish_url(&body) {
        Ok(url) => url,
        Err(err) => return Err(map_input(err, &Secret::new(&body.key))),
    };
    let key = Secret::new(body.key);
    let dest = match st.store.add(&body.name, &url, key) {
        Ok(dest) => dest,
        Err(err) => return Err(map_store(err)),
    };
    Ok((StatusCode::CREATED, Json(public_dest(&dest))))
}

fn publish_url(body: &AddBody) -> Result<String, InputError> {
    let id = body
        .preset
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let Some(id) = id else {
        return required_url(body, "destination url");
    };
    let preset = presets::get(id).ok_or_else(|| InputError::UnknownPreset(id.to_string()))?;
    match preset.url {
        Some(url) => Ok(url.to_string()),
        None => required_url(body, preset.server_label.unwrap_or("destination url")),
    }
}

fn required_url(body: &AddBody, label: &str) -> Result<String, InputError> {
    let url = body.url.as_deref().unwrap_or("").trim();
    if url.is_empty() {
        Err(InputError::Empty(label.to_string()))
    } else {
        Ok(url.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
enum InputError {
    #[error("unknown preset {0}")]
    UnknownPreset(String),
    #[error("{0} is empty")]
    Empty(String),
}

impl InputError {
    fn redact(self, key: &Secret) -> String {
        let exposed = key.expose();
        let text = self.to_string();
        if exposed.is_empty() {
            text
        } else {
            text.replace(exposed, "[redacted]")
        }
    }
}

const CLI_DEST_DENIED: &str = "command-line destinations cannot be changed";

fn stored_route_id(raw: &str) -> Result<StoredId, ApiError> {
    match DestId::parse_api(raw) {
        Ok(DestId::Stored(id)) => Ok(id),
        Ok(DestId::Cli(_)) => Err(ApiError::Conflict(CLI_DEST_DENIED.into())),
        Err(()) => Err(ApiError::BadPath),
    }
}

async fn remove(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = stored_route_id(&id)?;
    st.store.remove(id).map_err(map_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_enabled(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Result<StatusCode, ApiError> {
    let id = stored_route_id(&id)?;
    st.store.set_enabled(id, body.enabled).map_err(map_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_key(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<KeyBody>,
) -> Result<StatusCode, ApiError> {
    let id = stored_route_id(&id)?;
    st.store
        .set_key(id, Secret::new(body.key))
        .map_err(map_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn whip_offer(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let offer = match std::str::from_utf8(&body) {
        Ok(offer) if offer.contains("v=0") => offer,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "expected an SDP offer".into(),
                }),
            )
                .into_response();
        }
    };
    let host = header_str(&headers, header::HOST.as_str());
    match st.whip.start(offer, host).await {
        Ok(answer) => (
            StatusCode::CREATED,
            [
                (header::CONTENT_TYPE, "application/sdp"),
                (header::LOCATION, "/api/whip"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            answer,
        )
            .into_response(),
        Err(WhipError::Busy) => (
            StatusCode::CONFLICT,
            Json(ErrorBody {
                error: "a publisher is already connected".into(),
            }),
        )
            .into_response(),
        Err(WhipError::Bad(error)) => {
            eprintln!("streambot: whip rejected: {error}");
            (StatusCode::BAD_REQUEST, Json(ErrorBody { error })).into_response()
        }
    }
}

async fn whip_stop(State(st): State<AppState>) -> StatusCode {
    if st.whip.stop().await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn set_relay(State(st): State<AppState>, Json(body): Json<RelayBody>) -> Json<RelayBody> {
    st.relay.set(body.relaying);
    Json(RelayBody {
        relaying: st.relay.get(),
    })
}

fn public_dest(dest: &Destination) -> PublicDest {
    PublicDest {
        id: dest.id(),
        name: dest.name().to_string(),
        url: redact_stream_url(dest.url()),
        enabled: dest.enabled(),
        key_set: !dest.key().expose().is_empty(),
    }
}

fn map_input(err: InputError, key: &Secret) -> ApiError {
    ApiError::Bad(err.redact(key))
}

fn map_store(err: crate::store::Error) -> ApiError {
    match err {
        crate::store::Error::Unknown(id) => ApiError::NotFound(format!("unknown destination {id}")),
        crate::store::Error::LockPoisoned => {
            ApiError::Store("destination store lock poisoned".into())
        }
        other => ApiError::Bad(other.to_string()),
    }
}

#[derive(Debug, thiserror::Error)]
enum ApiError {
    #[error("{0}")]
    Bad(String),
    #[error("{0}")]
    Conflict(String),
    #[error("Invalid URL: destination id must be a number")]
    BadPath,
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Store(String),
}

impl ApiError {
    fn error(&self) -> &str {
        match self {
            Self::Bad(error)
            | Self::Conflict(error)
            | Self::Forbidden(error)
            | Self::NotFound(error)
            | Self::Store(error) => error,
            Self::BadPath => "Invalid URL: destination id must be a number",
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self {
            ApiError::Bad(_) | ApiError::BadPath => StatusCode::BAD_REQUEST,
            ApiError::Conflict(_) => StatusCode::CONFLICT,
            ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
            ApiError::NotFound(_) => StatusCode::NOT_FOUND,
            ApiError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if matches!(self, ApiError::BadPath) {
            return (status, self.error().to_string()).into_response();
        }
        (
            status,
            Json(ErrorBody {
                error: self.error().to_string(),
            }),
        )
            .into_response()
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Serialize)]
struct StatusBody {
    #[serde(flatten)]
    snap: Snapshot,
    listen: ListenBody,
}

#[derive(Serialize)]
struct ListenBody {
    host: String,
    port: u16,
    url: String,
    key_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

#[derive(Serialize)]
struct IngestKeyBody {
    key: String,
}

#[derive(Serialize)]
struct DestList {
    destinations: Vec<PublicDest>,
}

#[derive(Serialize)]
struct PublicDest {
    id: DestId,
    name: String,
    url: String,
    enabled: bool,
    key_set: bool,
}

#[derive(Serialize)]
struct PresetList {
    presets: Vec<PresetBody>,
}

#[derive(Serialize)]
struct PresetBody {
    id: &'static str,
    name: &'static str,
    url: Option<String>,
    server_label: Option<&'static str>,
    key_label: &'static str,
}

#[derive(Deserialize)]
struct AddBody {
    name: String,
    #[serde(default)]
    url: Option<String>,
    key: String,
    #[serde(default)]
    preset: Option<String>,
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

#[derive(Deserialize)]
struct KeyBody {
    key: String,
}

#[derive(Deserialize, Serialize)]
struct RelayBody {
    relaying: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ParseError, StoredId};
    use crate::store::Error as StoreError;
    use axum::http::HeaderValue;
    use axum::response::IntoResponse;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn error_variants_map_to_status_and_sentence() {
        let rows = [
            (
                map_store(StoreError::Unknown(StoredId::new(9))),
                StatusCode::NOT_FOUND,
                "unknown destination 9",
            ),
            (
                map_store(StoreError::LockPoisoned),
                StatusCode::INTERNAL_SERVER_ERROR,
                "destination store lock poisoned",
            ),
            (
                map_store(StoreError::EmptyKey),
                StatusCode::BAD_REQUEST,
                "stream key is empty",
            ),
            (
                map_store(StoreError::Parse(ParseError::Userinfo)),
                StatusCode::BAD_REQUEST,
                "Remove the user:password@ part from the server URL. Put the key in Stream key.",
            ),
            (
                ApiError::BadPath,
                StatusCode::BAD_REQUEST,
                "Invalid URL: destination id must be a number",
            ),
            (
                ApiError::Conflict(CLI_DEST_DENIED.into()),
                StatusCode::CONFLICT,
                "command-line destinations cannot be changed",
            ),
            (
                ApiError::Forbidden("ingest key is only shown on loopback".into()),
                StatusCode::FORBIDDEN,
                "ingest key is only shown on loopback",
            ),
            (
                map_input(
                    InputError::UnknownPreset("pasted-key".into()),
                    &Secret::new("pasted-key"),
                ),
                StatusCode::BAD_REQUEST,
                "unknown preset [redacted]",
            ),
        ];
        for (err, status, sentence) in rows {
            assert_eq!(err.error(), sentence);
            assert_eq!(err.into_response().status(), status);
        }
    }

    #[test]
    fn design_assets_are_linked_and_embedded() {
        let page = include_str!("dashboard.html");
        assert!(page.contains("typeof dest.id === \"string\""));
        assert!(page.contains("id=\"preset\""));
        assert!(page.contains("/assets/tokens.css"));
        assert!(page.contains("/assets/components.css"));
        assert!(page.contains("/favicon.svg?v=3"));
        assert!(page.contains("width=\"8.5\""));
        assert!(page.contains("width=\"15.5\""));
        assert!(!page.contains("sb-mark\" aria-hidden=\"true\"></span>"));
        assert!(page.contains("class=\"sb-app\""));
        assert!(page.contains("Stream Bot"));
        assert!(page.contains(">Go live<"));
        assert!(page.contains(">Pause sending<"));
        assert!(page.contains("Resume sending"));
        assert!(page.contains("Disconnected from Stream Bot. Retrying…"));
        assert!(page.contains("Live on "));
        assert!(page.contains("Set OBS to H.264, keyframe every 2s, no B-frames."));
        assert!(!page.contains("id=\"relay-state\""));
        assert!(page.contains("id=\"cam-btn\""));
        assert!(page.contains("id=\"live-start\""));
        assert!(page.contains("id=\"area-btn\""));
        assert!(page.contains("id=\"obs-btn\""));
        assert!(page.contains("Allow camera and mic"));
        assert!(page.contains(">No source<"));
        assert!(page.contains("Pick a camera or screen first."));
        assert!(page.contains("Get stream key"));
        assert!(page.contains("value=\"youtube\""));
        assert!(page.contains("YouTube is filled in; paste your stream key."));
        assert!(!page.contains("a.rtmps.youtube.com"));
        assert!(!page.contains("rtmp://127.0.0.1:1935/live"));
        let mark = include_str!("assets/logos/option-3-mark.svg");
        assert!(mark.contains("Stream Bot"));
        let license = include_str!("assets/fonts/OFL.txt");
        assert!(license.contains("SIL Open Font License"));
        assert_eq!(asset_response("tokens.css").status(), StatusCode::OK);
        assert_eq!(asset_response("components.css").status(), StatusCode::OK);
        assert_eq!(asset_response("logo.svg").status(), StatusCode::OK);
        assert_eq!(
            asset_response("fonts/geist-sans-400.woff2").status(),
            StatusCode::OK
        );
        assert_eq!(asset_response("fonts/OFL.txt").status(), StatusCode::OK);
        assert_eq!(
            asset_response("../dashboard.html").status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            asset_response("missing.css").status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            asset_response("logos/option-1-mark.svg").status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            asset_response("logos/option-3-mark.svg").status(),
            StatusCode::OK
        );
    }

    #[test]
    fn token_compare_rejects_a_different_length_and_value() {
        let token = Secret::new("abc");
        assert!(token_eq(&token, "abc"));
        assert!(!token_eq(&token, "abd"));
        assert!(!token_eq(&token, "abcd"));
        assert!(!token_eq(&Secret::new("abcd"), "abc"));
        assert!(!token_eq(&Secret::new("token"), ""));
    }

    #[test]
    fn host_allowlist_accepts_loopback_names_and_configured_hosts() {
        let open = HostAllow::from_bound(
            "0.0.0.0:8080".parse().unwrap(),
            " lan.example , box.local:9090 ",
        )
        .unwrap();
        assert!(open.permits("127.0.0.1:8080"));
        assert!(open.permits("127.0.0.1:54321"));
        assert!(open.permits("LocalHost:8080"));
        assert!(open.permits("[::1]:8080"));
        assert!(open.permits("[0:0:0:0:0:0:0:1]:9"));
        assert!(open.permits("0.0.0.0:8080"));
        assert!(!open.permits("0.0.0.0:1"));
        assert!(open.permits("lan.example:8080"));
        assert!(open.permits("LAN.example:8080"));
        assert!(!open.permits("lan.example:9090"));
        assert!(open.permits("box.local:9090"));
        assert!(!open.permits("box.local:8080"));
        assert!(!open.permits("attacker.example:8080"));
        assert!(!open.permits("attacker.example:54321"));
        assert!(!open.permits(""));

        let loopback = HostAllow::from_bound("127.0.0.1:8080".parse().unwrap(), "").unwrap();
        assert!(loopback.permits("127.0.0.1:8080"));
        assert!(loopback.permits("localhost:8080"));
        assert!(!loopback.permits("attacker.example:8080"));

        let err = HostAllow::from_bound("127.0.0.1:8080".parse().unwrap(), "bad host").unwrap_err();
        assert!(err.contains("bad STREAMBOT_ALLOWED_HOSTS"), "{err}");
        assert!(err.contains("bad host"), "{err}");
        assert!(HostAllow::from_bound("127.0.0.1:8080".parse().unwrap(), "[::1").is_err());
        assert!(HostAllow::from_bound("127.0.0.1:8080".parse().unwrap(), " , ").is_ok());
    }

    #[test]
    fn origin_must_name_an_allowed_host() {
        let hosts =
            HostAllow::from_bound("127.0.0.1:8080".parse().unwrap(), "lan.example").unwrap();
        assert!(origin_allowed("http://127.0.0.1:8080", &hosts));
        assert!(origin_allowed("http://localhost:9", &hosts));
        assert!(origin_allowed("http://lan.example:8080", &hosts));
        assert!(!origin_allowed("https://evil.example", &hosts));
        assert!(!origin_allowed("http://lan.example:9", &hosts));
        assert!(!origin_allowed("null", &hosts));

        let mut headers = HeaderMap::new();
        headers.insert("origin", HeaderValue::from_static("https://evil.example"));
        headers.insert("host", HeaderValue::from_static("127.0.0.1:8080"));
        assert!(cross_origin(&headers, &hosts));

        headers.insert("origin", HeaderValue::from_static("http://127.0.0.1:8080"));
        assert!(!cross_origin(&headers, &hosts));

        headers.insert("origin", HeaderValue::from_static("http://localhost:8080"));
        assert!(!cross_origin(&headers, &hosts));

        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(cross_origin(&headers, &hosts));
    }

    #[test]
    fn fixed_preset_supplies_the_server_and_per_stream_presets_need_one() {
        let youtube = AddBody {
            name: "yt".into(),
            url: Some("rtmp://evil.example/live".into()),
            key: "pasted-key".into(),
            preset: Some("youtube".into()),
        };
        assert_eq!(
            publish_url(&youtube).unwrap(),
            "rtmps://a.rtmps.youtube.com/live2"
        );
        let kick = AddBody {
            name: "kick".into(),
            url: None,
            key: "pasted-key".into(),
            preset: Some(" kick ".into()),
        };
        let err = publish_url(&kick).unwrap_err().to_string();
        assert!(err.contains("Stream URL"), "{err}");
        assert!(!err.contains("pasted-key"), "{err}");
        assert!(publish_url(&AddBody {
            name: "nope".into(),
            url: None,
            key: "pasted-key".into(),
            preset: Some("nope".into()),
        })
        .unwrap_err()
        .to_string()
        .contains("unknown preset"));
        let custom = AddBody {
            name: "c".into(),
            url: Some(" rtmp://127.0.0.1/live ".into()),
            key: "pasted-key".into(),
            preset: None,
        };
        assert_eq!(publish_url(&custom).unwrap(), "rtmp://127.0.0.1/live");
    }

    #[test]
    fn status_omits_a_required_ingest_key_and_names_the_bound_port() {
        let secret = "ingest-hidden-key-44c0aa19";
        let locked =
            ListenInfo::from_bound("0.0.0.0:1935".parse().unwrap(), Some(Secret::new(secret)));
        let json = serde_json::to_string(&locked.body()).unwrap();
        assert!(json.contains("\"key_required\":true"), "{json}");
        assert!(json.contains("rtmp://127.0.0.1:1935/live"), "{json}");
        assert!(!json.contains(secret), "{json}");
        assert!(!json.contains("\"key\""), "{json}");
        assert_eq!(locked.reveal(), secret);
        assert!(!peer_may_see_ingest_key(IpAddr::from([192, 0, 2, 10])));
        assert!(peer_may_see_ingest_key(IpAddr::from([127, 0, 0, 1])));
        assert!(peer_may_see_ingest_key(IpAddr::from([
            0, 0, 0, 0, 0, 0, 0, 1
        ])));

        let open = ListenInfo::from_bound("127.0.0.1:0".parse().unwrap(), None);
        let json = serde_json::to_string(&open.body()).unwrap();
        assert!(json.contains("\"key\":\"live\""), "{json}");
        assert!(json.contains("\"key_required\":false"), "{json}");
        assert!(json.contains("\"port\":0"), "{json}");
        assert_eq!(open.reveal(), "live");

        let v6 = ListenInfo::from_bound("[::1]:1935".parse().unwrap(), None);
        assert_eq!(v6.body().url, "rtmp://[::1]:1935/live");
    }

    #[tokio::test]
    async fn loopback_can_read_the_ingest_key_and_status_cannot() {
        let secret = "ingest-show-key-91aa07c4e0b1";
        let dir = std::env::temp_dir().join(format!(
            "streambot-ingest-key-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _clean = CleanDir(dir.clone());
        let store = Arc::new(crate::store::Store::open(&dir).unwrap());
        let relay = Arc::new(crate::status::RelaySwitch::new());
        let board = Arc::new(crate::status::Board::new(Arc::clone(&relay)));
        let slot = crate::source::SourceSlot::new();
        let (joins, _rx) = tokio::sync::mpsc::channel(1);
        let whip_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let whip =
            crate::whip::WhipHub::new(whip_sock, slot, joins, Arc::clone(&board), None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(
            store,
            board,
            relay,
            None,
            whip,
            ListenInfo::from_bound("127.0.0.1:1935".parse().unwrap(), Some(Secret::new(secret))),
            HostAllow::from_bound(addr, "").unwrap(),
            Vec::new(),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        let status = http_get(&addr, "/api/status").await;
        assert!(status.contains("\"key_required\":true"), "{status}");
        assert!(!status.contains(secret), "{status}");
        assert!(status.contains("\"relaying\":true"), "{status}");
        let shown = http_get(&addr, "/api/ingest-key").await;
        assert!(shown.contains(secret), "{shown}");
        server.abort();
    }

    async fn http_get(addr: &SocketAddr, path: &str) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut last = String::new();
            for _ in 0..50 {
                match tokio::net::TcpStream::connect(*addr).await {
                    Ok(mut stream) => {
                        let req = format!(
                            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
                        );
                        stream.write_all(req.as_bytes()).await.unwrap();
                        let mut buf = Vec::new();
                        stream.read_to_end(&mut buf).await.unwrap();
                        return String::from_utf8(buf).unwrap();
                    }
                    Err(err) => {
                        last = err.to_string();
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
            panic!("{path} did not accept a connection: {last}");
        })
        .await
        .unwrap()
    }

    async fn http_send(addr: &SocketAddr, method: &str, path: &str, body: &str) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut last = String::new();
            for _ in 0..50 {
                match tokio::net::TcpStream::connect(*addr).await {
                    Ok(mut stream) => {
                        let mut req = format!(
                            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
                        );
                        if !body.is_empty() {
                            req.push_str("Content-Type: application/json\r\n");
                            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
                        }
                        req.push_str("\r\n");
                        req.push_str(body);
                        stream.write_all(req.as_bytes()).await.unwrap();
                        let mut buf = Vec::new();
                        stream.read_to_end(&mut buf).await.unwrap();
                        return String::from_utf8(buf).unwrap();
                    }
                    Err(err) => {
                        last = err.to_string();
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
            panic!("{path} did not accept a connection: {last}");
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cli_destination_routes_return_a_clear_error() {
        let dir = std::env::temp_dir().join(format!(
            "streambot-cli-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _clean = CleanDir(dir.clone());
        let store = Arc::new(crate::store::Store::open(&dir).unwrap());
        let relay = Arc::new(crate::status::RelaySwitch::new());
        let board = Arc::new(crate::status::Board::new(Arc::clone(&relay)));
        let slot = crate::source::SourceSlot::new();
        let (joins, _rx) = tokio::sync::mpsc::channel(1);
        let whip_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let whip =
            crate::whip::WhipHub::new(whip_sock, slot, joins, Arc::clone(&board), None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(
            store,
            board,
            relay,
            None,
            whip,
            ListenInfo::from_bound("127.0.0.1:1935".parse().unwrap(), None),
            HostAllow::from_bound(addr, "").unwrap(),
            Vec::new(),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let deleted = http_send(&addr, "DELETE", "/api/destinations/cli-1", "").await;
        assert!(deleted.contains(" 409 "), "{deleted}");
        assert!(
            deleted.contains("command-line destinations cannot be changed"),
            "{deleted}"
        );
        let enabled = http_send(
            &addr,
            "POST",
            "/api/destinations/cli-1/enabled",
            "{\"enabled\":false}",
        )
        .await;
        assert!(enabled.contains(" 409 "), "{enabled}");
        assert!(
            enabled.contains("command-line destinations cannot be changed"),
            "{enabled}"
        );
        let key = http_send(
            &addr,
            "POST",
            "/api/destinations/cli-1/key",
            "{\"key\":\"abc\"}",
        )
        .await;
        assert!(key.contains(" 409 "), "{key}");
        assert!(
            key.contains("command-line destinations cannot be changed"),
            "{key}"
        );
        let bad = http_send(&addr, "DELETE", "/api/destinations/nope", "").await;
        assert!(bad.contains(" 400 "), "{bad}");
        assert!(bad.contains("Invalid URL:"), "{bad}");
        let missing = http_send(&addr, "DELETE", "/api/destinations/9", "").await;
        assert!(missing.contains(" 404 "), "{missing}");
        assert!(missing.contains("unknown destination 9"), "{missing}");
        server.abort();
    }

    #[tokio::test]
    async fn area_capture_route_serves_the_module() {
        let dir = std::env::temp_dir().join(format!(
            "streambot-area-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _clean = CleanDir(dir.clone());
        let store = Arc::new(crate::store::Store::open(&dir).unwrap());
        let relay = Arc::new(crate::status::RelaySwitch::new());
        let board = Arc::new(crate::status::Board::new(Arc::clone(&relay)));
        let slot = crate::source::SourceSlot::new();
        let (joins, _rx) = tokio::sync::mpsc::channel(1);
        let whip_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let whip =
            crate::whip::WhipHub::new(whip_sock, slot, joins, Arc::clone(&board), None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(
            store,
            board,
            relay,
            None,
            whip,
            ListenInfo::from_bound("127.0.0.1:1935".parse().unwrap(), None),
            HostAllow::from_bound(addr, "").unwrap(),
            Vec::new(),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let response = tokio::time::timeout(Duration::from_secs(5), async {
            let mut last = String::new();
            for _ in 0..50 {
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(mut stream) => {
                        let req = format!(
                            "GET /area-capture.js HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
                        );
                        stream.write_all(req.as_bytes()).await.unwrap();
                        let mut buf = Vec::new();
                        stream.read_to_end(&mut buf).await.unwrap();
                        return String::from_utf8(buf).unwrap();
                    }
                    Err(err) => {
                        last = err.to_string();
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
            panic!("area-capture.js did not accept a connection: {last}");
        })
        .await
        .unwrap();
        server.abort();
        let head = response.split("\r\n\r\n").next().unwrap_or("");
        assert!(response.starts_with("HTTP/1.1 200"), "status line: {head}");
        assert!(
            head.to_ascii_lowercase().contains("text/javascript"),
            "headers: {head}"
        );
        assert!(response.contains("function cropStream"));
        assert!(response.contains("function attachAreaPicker"));
    }

    struct CleanDir(std::path::PathBuf);
    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
