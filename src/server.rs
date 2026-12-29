use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    REFERRER_POLICY, RETRY_AFTER, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::get;
use sha2::{Digest, Sha256};
use sqlx::mysql::MySqlPool;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeader;

use crate::config::{Config, TEAM_ID, is_loopback};
use crate::espn::Espn;
use crate::report::load::load_dataset;
use crate::{api, sync};

/// Built by `npm run build`; paths are relative to the repo root.
pub const DIST: &str = "web/dist";

/// Requests one address may make per minute: to everything, and to start a
/// sync (wrong secrets count).
const REQUESTS_PER_MINUTE: u32 = 300;
const SYNCS_PER_MINUTE: u32 = 5;
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// No route reads more than an empty body.
const BODY_LIMIT: usize = 1024;
/// A request that isn't finished within this window is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Sent with every response. The page's scripts and styles are its own
/// files, plus style attributes it writes.
const SECURITY_HEADERS: [(HeaderName, &str); 5] = [
    (
        CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
    ),
    (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (X_FRAME_OPTIONS, "DENY"),
    (REFERRER_POLICY, "no-referrer"),
    (
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    ),
];

/// What the routes need from the database and ESPN.
trait Backend: Send + Sync + 'static {
    /// Every document of the API by path, as JSON.
    fn documents(&self) -> impl Future<Output = Result<Vec<(String, Vec<u8>)>>> + Send;
    fn checked_at(&self) -> impl Future<Output = Result<Option<String>>> + Send;
    fn sync(&self) -> impl Future<Output = Result<sync::SyncResult>> + Send;
}

struct Live {
    pool: MySqlPool,
    espn: Espn,
}

impl Backend for Live {
    async fn documents(&self) -> Result<Vec<(String, Vec<u8>)>> {
        api::documents(&load_dataset(&self.pool, TEAM_ID).await?)
    }

    async fn checked_at(&self) -> Result<Option<String>> {
        sync::checked_at(&self.pool).await
    }

    async fn sync(&self) -> Result<sync::SyncResult> {
        sync::sync_games(&self.pool, &self.espn, |line| println!("[sync] {line}")).await
    }
}

/// Where one address stands in its minute.
struct Budget {
    limit: u32,
    remaining: u32,
    /// Seconds until the minute ends, rounded up.
    reset: u64,
    exceeded: bool,
}

/// At most `max` requests per address in a minute that starts with the
/// address's first request.
struct RateLimit {
    max: u32,
    /// Start of the running minute and the requests counted in it.
    hits: std::sync::Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RateLimit {
    /// Above this many addresses, the ones whose minute has ended are dropped.
    const PRUNE_ABOVE: usize = 5000;

    fn new(max: u32) -> Self {
        Self {
            max,
            hits: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Counts a request from `address`.
    fn hit(&self, address: IpAddr, now: Instant) -> Budget {
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hits.len() > Self::PRUNE_ABOVE {
            hits.retain(|_, (started, _)| now.duration_since(*started) < RATE_WINDOW);
        }
        let (started, count) = hits.entry(address).or_insert((now, 0));
        if now.duration_since(*started) >= RATE_WINDOW {
            (*started, *count) = (now, 0);
        }
        *count = count.saturating_add(1);
        let left = RATE_WINDOW - now.duration_since(*started);
        Budget {
            limit: self.max,
            remaining: self.max.saturating_sub(*count),
            reset: left.as_millis().div_ceil(1000) as u64,
            exceeded: *count > self.max,
        }
    }
}

/// The visitor's address. A tunnel or reverse proxy on this machine connects
/// from loopback and names the visitor in X-Forwarded-For; only then is that
/// header believed, read from the right until the first address that isn't
/// this machine's. An entry the visitor wrote themselves sits further left.
fn client_address(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .rev();
    let mut address = peer.to_canonical();
    for entry in forwarded {
        if !address.is_loopback() {
            break;
        }
        match entry.parse::<IpAddr>() {
            Ok(next) => address = next.to_canonical(),
            Err(_) => break,
        }
    }
    address
}

struct AppState<B> {
    backend: B,
    /// The API's documents by path, ready to send. They only change when a
    /// sync stores games, so they're built once and kept until then. The lock
    /// also makes concurrent first requests wait for one build instead of
    /// starting their own.
    built: Mutex<Option<Arc<HashMap<String, Bytes>>>>,
    /// Held for the length of a sync, so two never run at once.
    syncing: Mutex<()>,
    sync_secret: Option<String>,
    requests: RateLimit,
    sync_requests: RateLimit,
}

impl<B: Backend> AppState<B> {
    fn new(backend: B, sync_secret: Option<String>) -> Self {
        Self {
            backend,
            built: Mutex::new(None),
            syncing: Mutex::new(()),
            sync_secret,
            requests: RateLimit::new(REQUESTS_PER_MINUTE),
            sync_requests: RateLimit::new(SYNCS_PER_MINUTE),
        }
    }

    async fn built(&self) -> Result<Arc<HashMap<String, Bytes>>> {
        let mut cached = self.built.lock().await;
        if let Some(built) = cached.as_ref() {
            return Ok(built.clone());
        }
        let built: Arc<HashMap<String, Bytes>> = Arc::new(
            self.backend
                .documents()
                .await?
                .into_iter()
                .map(|(path, json)| (path, Bytes::from(json)))
                .collect(),
        );
        *cached = Some(built.clone());
        Ok(built)
    }

    /// The caller holds `syncing`.
    async fn sync(&self) -> Result<sync::SyncResult> {
        let result = self.backend.sync().await?;
        if result.added + result.updated > 0 {
            *self.built.lock().await = None;
        }
        Ok(result)
    }
}

fn json_response(json: Bytes) -> axum::response::Response {
    (
        [
            (CONTENT_TYPE, "application/json"),
            (CACHE_CONTROL, "no-cache"),
        ],
        json,
    )
        .into_response()
}

fn serialized(value: &impl serde::Serialize) -> axum::response::Response {
    match serde_json::to_vec(value) {
        Ok(json) => json_response(Bytes::from(json)),
        Err(error) => server_error(error.into()),
    }
}

fn server_error(error: anyhow::Error) -> axum::response::Response {
    eprintln!("{error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong.").into_response()
}

/// One of the built documents, by the request's path.
async fn document<B: Backend>(
    State(state): State<Arc<AppState<B>>>,
    uri: Uri,
) -> axum::response::Response {
    match state.built().await {
        Ok(built) => match built.get(uri.path()) {
            Some(json) => json_response(json.clone()),
            None => (StatusCode::NOT_FOUND, "Not found").into_response(),
        },
        Err(error) => server_error(error),
    }
}

async fn sync_status<B: Backend>(
    State(state): State<Arc<AppState<B>>>,
) -> axum::response::Response {
    match state.backend.checked_at().await {
        Ok(checked_at) => serialized(&api::SyncStatus { checked_at }),
        Err(error) => server_error(error),
    }
}

/// Hashed first, so the comparison takes the same time whatever the lengths.
fn same_secret(given: &str, secret: &str) -> bool {
    Sha256::digest(given)
        .as_slice()
        .ct_eq(Sha256::digest(secret).as_slice())
        .into()
}

/// The refusal to send unless the request may start a sync.
fn unauthorized(secret: Option<&str>, headers: &HeaderMap) -> Option<axum::response::Response> {
    // Browsers say where a request comes from; one sent by another site's page is refused.
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin")
    {
        return Some((StatusCode::FORBIDDEN, "Forbidden").into_response());
    }
    let Some(secret) = secret else {
        return Some((StatusCode::FORBIDDEN, "Forbidden").into_response());
    };
    let given = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|given| !given.is_empty());
    if given.is_some_and(|given| same_secret(given, secret)) {
        return None;
    }
    Some(
        (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Bearer")],
            "Unauthorized",
        )
            .into_response(),
    )
}

/// The refusal to send when the request has a body.
async fn body_refused(headers: &HeaderMap, body: Body) -> Option<axum::response::Response> {
    let too_large = || (StatusCode::PAYLOAD_TOO_LARGE, "Bad request").into_response();
    let announced = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if announced.is_some_and(|length| length > BODY_LIMIT) {
        return Some(too_large());
    }
    match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) if bytes.is_empty() => None,
        Ok(_) => Some((StatusCode::BAD_REQUEST, "Bad request").into_response()),
        Err(_) => Some(too_large()),
    }
}

/// Starts a sync unless one is running.
async fn sync_now<B: Backend>(
    State(state): State<Arc<AppState<B>>>,
    headers: HeaderMap,
    body: Body,
) -> axum::response::Response {
    if let Some(refusal) = unauthorized(state.sync_secret.as_deref(), &headers) {
        return refusal;
    }
    if let Some(refusal) = body_refused(&headers, body).await {
        return refusal;
    }
    let outcome = async {
        let result = match state.syncing.try_lock() {
            Ok(_running) => Some(state.sync().await?),
            Err(_) => None,
        };
        anyhow::Ok(api::SyncOutcome {
            busy: result.is_none(),
            added: result.as_ref().map_or(0, |r| r.added as i32),
            updated: result.as_ref().map_or(0, |r| r.updated as i32),
            checked_at: state.backend.checked_at().await?,
        })
    };
    match outcome.await {
        Ok(outcome) => serialized(&outcome),
        Err(error) => server_error(error),
    }
}

/// Counts the request against its address's budget, answers 429 once that is
/// spent, and puts the budget and the security headers on every response.
/// Cross-site sync POSTs are refused before the sync rate limiter counts them
/// so another site's page can't burn the owner's budget.
async fn guard<B: Backend>(
    State(state): State<Arc<AppState<B>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> axum::response::Response {
    let starts_sync = request.method() == Method::POST && request.uri().path() == "/api/sync";
    if starts_sync
        && request
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|site| site != "same-origin")
    {
        let mut response = (StatusCode::FORBIDDEN, "Forbidden").into_response();
        for (name, value) in SECURITY_HEADERS {
            response
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        return response;
    }
    let limit = if starts_sync {
        &state.sync_requests
    } else {
        &state.requests
    };
    let budget = limit.hit(client_address(peer.ip(), request.headers()), Instant::now());
    let mut response = if budget.exceeded {
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(RETRY_AFTER, HeaderValue::from(budget.reset))],
            "Too many requests",
        )
            .into_response()
    } else {
        match tokio::time::timeout(REQUEST_TIMEOUT, next.run(request)).await {
            Ok(response) => response,
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "Request timeout").into_response(),
        }
    };
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-ratelimit-limit", u64::from(budget.limit)),
        ("x-ratelimit-remaining", u64::from(budget.remaining)),
        ("x-ratelimit-reset", budget.reset),
    ] {
        headers.insert(HeaderName::from_static(name), HeaderValue::from(value));
    }
    for (name, value) in SECURITY_HEADERS {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Answers 404 for hidden files, trailing dots (portable across Windows),
/// and `.map`/`.svg` static assets.
async fn no_hidden_files(request: Request, next: Next) -> axum::response::Response {
    let path = request.uri().path();
    let bad_segment = |segment: &str| {
        segment.starts_with('.')
            || segment.ends_with('.')
            || segment.to_ascii_lowercase().starts_with("%2e")
            || segment.to_ascii_lowercase().ends_with("%2e")
    };
    let lower = path.to_ascii_lowercase();
    if path.split('/').any(bad_segment) || lower.ends_with(".map") || lower.ends_with(".svg") {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    next.run(request).await
}

/// Only successful responses get a cache header; errors stay uncached.
fn cache_on_success<B>(
    value: &'static str,
) -> impl Fn(&Response<B>) -> Option<HeaderValue> + Clone {
    move |res| {
        res.status()
            .is_success()
            .then(|| HeaderValue::from_static(value))
    }
}

/// The routes, with the built page read from `dist`. Serve it with
/// `into_make_service_with_connect_info::<SocketAddr>()`: `guard` needs the
/// peer's address.
fn app<B: Backend>(state: Arc<AppState<B>>, dist: &Path) -> Router {
    let not_found = || async { (StatusCode::NOT_FOUND, "Not found") };
    // Vite puts a content hash in every file name under assets/.
    let assets = ServeDir::new(dist.join("assets")).not_found_service(get(not_found));
    let pages = ServeDir::new(dist).not_found_service(get(not_found));
    Router::new()
        .route("/api/report", get(document::<B>))
        .route("/api/shots", get(document::<B>))
        .route("/api/games/{id}", get(document::<B>))
        .route("/api/players/{id}", get(document::<B>))
        .route("/api/sync", get(sync_status::<B>).post(sync_now::<B>))
        .with_state(state.clone())
        .nest_service(
            "/assets",
            SetResponseHeader::overriding(
                assets,
                CACHE_CONTROL,
                cache_on_success("public, max-age=31536000, immutable"),
            ),
        )
        .fallback_service(SetResponseHeader::overriding(
            pages,
            CACHE_CONTROL,
            cache_on_success("no-cache"),
        ))
        .layer(middleware::from_fn(no_hidden_files))
        .layer(middleware::from_fn_with_state(state, guard::<B>))
}

/// Syncs once at startup, then every `minutes` (0 = only once). A tick missed
/// during a long sync is skipped.
async fn sync_loop<B: Backend>(state: Arc<AppState<B>>, minutes: u64) {
    let mut ticks = (minutes > 0).then(|| {
        let mut interval = tokio::time::interval(Duration::from_secs(minutes * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval
    });
    loop {
        if let Some(ticks) = ticks.as_mut() {
            ticks.tick().await;
        }
        let _running = state.syncing.lock().await;
        if let Err(error) = state.sync().await {
            eprintln!("[sync] failed: {error:#}");
        }
        drop(_running);
        if ticks.is_none() {
            return;
        }
    }
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                eprintln!("can't listen for SIGTERM: {error}");
                let _ = interrupt.await;
                return;
            }
        };
    tokio::select! {
        _ = interrupt => {}
        _ = terminate.recv() => {}
    }
}

pub async fn serve(config: &Config, pool: MySqlPool) -> Result<()> {
    let state = Arc::new(AppState::new(
        Live {
            pool,
            espn: Espn::new()?,
        },
        config.sync_secret.clone(),
    ));
    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port))
        .await
        .with_context(|| format!("listening on {}:{}", config.host, config.port))?;
    println!("Listening on http://{}:{}", config.host, config.port);
    if !is_loopback(&config.host) {
        eprintln!(
            "HOST is {}: other machines can reach this server directly, and the sync secret travels unencrypted.",
            config.host
        );
    }

    let syncing = tokio::spawn(sync_loop(state.clone(), config.sync_interval_minutes));
    let service =
        app(state.clone(), Path::new(DIST)).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    // A sync cut off here rolls back its open transaction.
    syncing.abort();
    let _ = syncing.await;
    state.backend.pool.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tower::ServiceExt;

    use super::*;

    #[derive(Default)]
    struct Fake {
        syncs: AtomicUsize,
        builds: AtomicUsize,
        /// A sync waits for this before it returns.
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    impl Backend for Fake {
        async fn documents(&self) -> Result<Vec<(String, Vec<u8>)>> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            Ok(vec![("/api/shots".into(), b"[]".to_vec())])
        }

        async fn checked_at(&self) -> Result<Option<String>> {
            Ok(Some("2026-11-14T00:00:00Z".into()))
        }

        async fn sync(&self) -> Result<sync::SyncResult> {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            Ok(sync::SyncResult {
                completed: 3,
                added: 1,
                updated: 2,
                failed: 0,
            })
        }
    }

    /// A built page with one asset in `dist`, next to a file the server must
    /// never send. Removed when dropped.
    struct Site(PathBuf);

    impl Site {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "knicks-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let dist = dir.join("dist");
            std::fs::create_dir_all(dist.join("assets")).unwrap();
            std::fs::write(dir.join("secret.txt"), "secret").unwrap();
            std::fs::write(dist.join("index.html"), "<!doctype html>").unwrap();
            std::fs::write(dist.join("assets/app-1.js"), "1").unwrap();
            std::fs::write(dist.join(".hidden"), "hidden").unwrap();
            Self(dir)
        }

        fn dist(&self) -> PathBuf {
            self.0.join("dist")
        }
    }

    impl Drop for Site {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Server {
        state: Arc<AppState<Fake>>,
        router: Router,
        _site: Site,
    }

    struct Answer {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    impl Answer {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(|value| value.to_str().unwrap())
        }
    }

    impl Server {
        fn new(sync_secret: Option<&str>) -> Self {
            Self::with(Fake::default(), sync_secret)
        }

        fn with(backend: Fake, sync_secret: Option<&str>) -> Self {
            let site = Site::new();
            let state = Arc::new(AppState::new(backend, sync_secret.map(str::to_owned)));
            Self {
                router: app(state.clone(), &site.dist()),
                state,
                _site: site,
            }
        }

        fn syncs(&self) -> usize {
            self.state.backend.syncs.load(Ordering::SeqCst)
        }

        /// A request as it arrives over a connection from `peer`.
        async fn send(
            &self,
            peer: &str,
            method: Method,
            uri: &str,
            headers: &[(&str, &str)],
            body: String,
        ) -> Answer {
            let mut request = Request::builder().method(method).uri(uri);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let peer: IpAddr = peer.parse().unwrap();
            let request = request
                .extension(ConnectInfo(SocketAddr::new(peer, 50000)))
                .body(Body::from(body))
                .unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let (parts, body) = response.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            Answer {
                status: parts.status,
                headers: parts.headers,
                body: String::from_utf8(bytes.to_vec()).unwrap(),
            }
        }

        async fn get(&self, uri: &str) -> Answer {
            self.send("127.0.0.1", Method::GET, uri, &[], String::new())
                .await
        }

        async fn post_sync(&self, headers: &[(&str, &str)]) -> Answer {
            self.send(
                "127.0.0.1",
                Method::POST,
                "/api/sync",
                headers,
                String::new(),
            )
            .await
        }
    }

    #[tokio::test]
    async fn post_sync_needs_the_secret() {
        let server = Server::new(Some("s3cret"));

        let missing = server.post_sync(&[]).await;
        assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
        assert_eq!(missing.header("www-authenticate"), Some("Bearer"));
        let wrong = server.post_sync(&[("authorization", "Bearer wrong")]).await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
        let bare = server.post_sync(&[("authorization", "s3cret")]).await;
        assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
        let cross_site = server
            .post_sync(&[
                ("authorization", "Bearer s3cret"),
                ("sec-fetch-site", "cross-site"),
            ])
            .await;
        assert_eq!(cross_site.status, StatusCode::FORBIDDEN);
        assert_eq!(server.syncs(), 0);

        let ok = server
            .post_sync(&[
                ("authorization", "Bearer s3cret"),
                ("sec-fetch-site", "same-origin"),
            ])
            .await;
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(ok.header("content-type"), Some("application/json"));
        assert_eq!(
            ok.body,
            r#"{"busy":false,"added":1,"updated":2,"checkedAt":"2026-11-14T00:00:00Z"}"#
        );
        assert_eq!(server.syncs(), 1);
    }

    #[tokio::test]
    async fn post_sync_is_off_without_a_configured_secret() {
        let server = Server::new(None);
        let res = server.post_sync(&[("authorization", "Bearer ")]).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN);
        assert_eq!(server.syncs(), 0);
    }

    #[tokio::test]
    async fn a_second_sync_request_during_a_sync_starts_none() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let server = Arc::new(Server::with(
            Fake {
                gate: Some(gate.clone()),
                ..Fake::default()
            },
            Some("s3cret"),
        ));
        let post = |server: Arc<Server>| async move {
            server
                .post_sync(&[("authorization", "Bearer s3cret")])
                .await
        };
        let first = tokio::spawn(post(server.clone()));
        while server.syncs() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            post(server.clone()).await.body,
            r#"{"busy":true,"added":0,"updated":0,"checkedAt":"2026-11-14T00:00:00Z"}"#
        );
        gate.notify_one();
        assert!(first.await.unwrap().body.starts_with(r#"{"busy":false,"#));
        assert_eq!(server.syncs(), 1);
    }

    #[tokio::test]
    async fn documents_are_built_once_and_again_after_a_sync_that_stored_games() {
        let server = Server::new(None);
        let builds = || server.state.backend.builds.load(Ordering::SeqCst);
        let res = server.get("/api/shots").await;
        assert_eq!(res.status, StatusCode::OK);
        assert_eq!(res.header("content-type"), Some("application/json"));
        assert_eq!(res.header("cache-control"), Some("no-cache"));
        assert_eq!(res.body, "[]");
        server.get("/api/shots").await;
        assert_eq!(builds(), 1);
        {
            let _running = server.state.syncing.lock().await;
            server.state.sync().await.unwrap();
        }
        server.get("/api/shots").await;
        assert_eq!(builds(), 2);
    }

    #[tokio::test]
    async fn unknown_and_malformed_ids_answer_a_plain_404() {
        let server = Server::new(None);
        for uri in [
            "/api/games/1",
            "/api/games/abc",
            "/api/players/-1",
            "/api/nope",
        ] {
            let res = server.get(uri).await;
            assert_eq!(res.status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(res.body, "Not found", "{uri}");
        }
    }

    #[tokio::test]
    async fn serves_the_built_page_with_its_cache_headers_and_nothing_outside_it() {
        let server = Server::new(None);
        let page = server.get("/").await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(page.header("content-type"), Some("text/html"));
        assert_eq!(page.header("cache-control"), Some("no-cache"));
        assert_eq!(page.body, "<!doctype html>");

        let asset = server.get("/assets/app-1.js").await;
        assert_eq!(
            asset.header("cache-control"),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(asset.body, "1");

        let etag = page.header("etag").unwrap();
        let again = server
            .send(
                "127.0.0.1",
                Method::GET,
                "/",
                &[("if-none-match", etag)],
                String::new(),
            )
            .await;
        assert_eq!(again.status, StatusCode::NOT_MODIFIED);

        let missing = server.get("/assets/nope.js").await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        assert_eq!(missing.header("cache-control"), None);

        for uri in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/..%2fsecret.txt",
            "/assets/..%2f..%2fsecret.txt",
            "/.hidden",
            "/assets%00",
        ] {
            let res = server.get(uri).await;
            assert_eq!(res.status, StatusCode::NOT_FOUND, "{uri}");
            assert_ne!(res.body, "secret", "{uri}");
            assert_ne!(res.body, "hidden", "{uri}");
        }
    }

    #[tokio::test]
    async fn every_response_carries_the_security_headers() {
        let server = Server::new(None);
        for uri in ["/", "/api/sync", "/nope"] {
            let res = server.get(uri).await;
            for (name, value) in SECURITY_HEADERS {
                assert_eq!(res.header(name.as_str()), Some(value), "{uri} {name}");
            }
        }
    }

    #[tokio::test]
    async fn sync_attempts_are_limited_per_visitor_read_from_the_proxys_header() {
        let server = Server::new(Some("s3cret"));
        // The tunnel connects from loopback and names the visitor in X-Forwarded-For.
        let attempt = async |visitor: &str, secret: &str| {
            let authorization = format!("Bearer {secret}");
            let forwarded = format!("10.9.9.9, {visitor}");
            server
                .post_sync(&[
                    ("authorization", &authorization),
                    ("x-forwarded-for", &forwarded),
                ])
                .await
        };
        for _ in 0..5 {
            assert_eq!(
                attempt("203.0.113.1", "wrong").await.status,
                StatusCode::UNAUTHORIZED
            );
        }
        let limited = attempt("203.0.113.1", "s3cret").await;
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.body, "Too many requests");
        let retry_after: u64 = limited.header("retry-after").unwrap().parse().unwrap();
        assert!((1..=60).contains(&retry_after));
        assert_eq!(server.syncs(), 0);
        // Another visitor has their own budget; the address a visitor claims for themselves is ignored.
        assert_eq!(
            attempt("203.0.113.2", "s3cret").await.status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_visitor_not_behind_a_local_proxy_cant_pick_their_address() {
        let server = Server::new(Some("s3cret"));
        let attempt = async |claimed: String| {
            server
                .send(
                    "198.51.100.7",
                    Method::POST,
                    "/api/sync",
                    &[
                        ("authorization", "Bearer wrong"),
                        ("x-forwarded-for", &claimed),
                    ],
                    String::new(),
                )
                .await
        };
        for i in 0..5 {
            assert_eq!(
                attempt(format!("203.0.113.{i}")).await.status,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            attempt("203.0.113.99".into()).await.status,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn a_request_body_is_refused() {
        let server = Server::new(Some("s3cret"));
        let post = async |body: String| {
            server
                .send(
                    "127.0.0.1",
                    Method::POST,
                    "/api/sync",
                    &[
                        ("authorization", "Bearer s3cret"),
                        ("content-type", "application/json"),
                    ],
                    body,
                )
                .await
        };
        let oversized = post(format!(r#"{{"padding":"{}"}}"#, "x".repeat(2000))).await;
        assert_eq!(oversized.status, StatusCode::PAYLOAD_TOO_LARGE);
        let small = post("{}".into()).await;
        assert_eq!(small.status, StatusCode::BAD_REQUEST);
        assert_eq!(server.syncs(), 0);
    }

    #[tokio::test]
    async fn requests_overall_are_limited_per_address() {
        let server = Server::new(None);
        for _ in 0..REQUESTS_PER_MINUTE {
            assert_eq!(server.get("/api/sync").await.status, StatusCode::OK);
        }
        let limited = server.get("/api/sync").await;
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.header("x-ratelimit-remaining"), Some("0"));
        assert!(limited.header("retry-after").is_some());
    }

    #[test]
    fn a_new_minute_starts_a_new_budget() {
        let limit = RateLimit::new(2);
        let address: IpAddr = "203.0.113.1".parse().unwrap();
        let start = Instant::now();
        assert!(!limit.hit(address, start).exceeded);
        assert!(!limit.hit(address, start).exceeded);
        let third = limit.hit(address, start + Duration::from_millis(59_500));
        assert!(third.exceeded);
        assert_eq!(third.reset, 1);
        assert!(!limit.hit(address, start + RATE_WINDOW).exceeded);
    }

    #[test]
    fn the_forwarded_header_counts_only_from_loopback() {
        let address = |peer: &str, forwarded: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", forwarded.parse().unwrap());
            client_address(peer.parse().unwrap(), &headers).to_string()
        };
        assert_eq!(address("127.0.0.1", "10.9.9.9, 203.0.113.1"), "203.0.113.1");
        assert_eq!(address("::1", "203.0.113.1, 127.0.0.1"), "203.0.113.1");
        assert_eq!(address("::ffff:127.0.0.1", "203.0.113.1"), "203.0.113.1");
        assert_eq!(address("198.51.100.7", "203.0.113.1"), "198.51.100.7");
        assert_eq!(address("127.0.0.1", "127.0.0.1"), "127.0.0.1");
    }

    #[tokio::test]
    async fn cross_site_sync_requests_dont_burn_the_sync_rate_limit() {
        let secret = "0123456789abcdef";
        let server = Server::new(Some(secret));
        for _ in 0..8 {
            let res = server.post_sync(&[("sec-fetch-site", "cross-site")]).await;
            assert_eq!(res.status, StatusCode::FORBIDDEN);
            assert!(res.header("content-security-policy").is_some());
        }
        let ok = server
            .post_sync(&[
                ("authorization", &format!("Bearer {secret}")),
                ("sec-fetch-site", "same-origin"),
            ])
            .await;
        assert_eq!(ok.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn trailing_dot_and_disallowed_asset_extensions_answer_404() {
        let server = Server::new(None);
        assert_eq!(
            server.get("/index.html.").await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            server.get("/assets/app.js.map").await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(server.get("/icon.svg").await.status, StatusCode::NOT_FOUND);
        assert_eq!(server.get("/index.html").await.status, StatusCode::OK);
    }
}
