//! HTTP and signaling run off the GTK thread. Camera data is copied at refresh.
use crate::{
    web_config::Config,
    web_ptz::PtzLeases,
    web_security::{self, Login},
};
use axum::{
    Json, Router,
    extract::{ConnectInfo, Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, oneshot};
use tower_service::Service as _;
use viewer_core::storage::Source;

type Sources = Arc<RwLock<Vec<Source>>>;
fn same_web_source(a: &Source, b: &Source) -> bool {
    a.id == b.id
        && a.address == b.address
        && a.username == b.username
        && a.password == b.password
        && a.profiles.len() == b.profiles.len()
        && a.profiles.iter().zip(&b.profiles).all(|(a, b)| {
            a.token == b.token && a.codec == b.codec && a.audio_codec == b.audio_codec
        })
}
/// The camera profile a browser session is bound to and may steer.
#[derive(Clone)]
struct Viewer {
    source: Source,
    camera_id: u64,
    token: String,
}
struct Session {
    viewer: Viewer,
    last_seen: Instant,
    _stream: web_media::Stream,
    _peer: web_media::Peer,
    _permit: OwnedSemaphorePermit,
}
struct App {
    config: Config,
    sources: Sources,
    extra_hosts: Vec<String>,
    media: Arc<web_media::MediaManager>,
    capacity: Arc<Semaphore>,
    versions: std::sync::Mutex<HashMap<u64, (Source, uuid::Uuid)>>,
    sessions: Mutex<HashMap<String, Session>>,
    ptz: Arc<PtzLeases>,
    ptz_support: PtzSupportCache,
    logins: web_security::LoginThrottle,
}

/// Bounds on what clients can hold open, so idle or slow connections cannot exhaust
/// the server.
#[derive(Clone, Copy)]
struct Limits {
    /// A new connection must start its first request within this time.
    first_request_timeout: Duration,
    /// A connection must send a complete request head within this time, including
    /// while it sits idle between keep-alive requests.
    header_read_timeout: Duration,
    /// Further connections wait in the listen backlog until one closes.
    max_connections: usize,
    /// Connections from one client address beyond this are closed at once, so one
    /// host cannot hold every slot.
    max_connections_per_client: usize,
}
const LIMITS: Limits = Limits {
    first_request_timeout: Duration::from_secs(5),
    header_read_timeout: Duration::from_secs(10),
    max_connections: 64,
    max_connections_per_client: 16,
};

/// Open connections per client address.
#[derive(Clone, Default)]
struct ClientConnections(Arc<std::sync::Mutex<HashMap<IpAddr, usize>>>);
/// Counts as one of its client's connections until dropped.
struct ClientConnection {
    clients: ClientConnections,
    ip: IpAddr,
}
impl ClientConnections {
    fn open(&self, ip: IpAddr, max: usize) -> Option<ClientConnection> {
        let ip = ip.to_canonical();
        let mut open = self.0.lock().unwrap();
        let count = open.entry(ip).or_default();
        if *count >= max {
            return None;
        }
        *count += 1;
        Some(ClientConnection {
            clients: self.clone(),
            ip,
        })
    }
}
impl Drop for ClientConnection {
    fn drop(&mut self) {
        let mut open = self.clients.0.lock().unwrap();
        if let Some(count) = open.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.ip);
            }
        }
    }
}
/// How long requests in progress may take to finish when the server stops.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long the server waits for cameras to acknowledge Stop when it stops. A camera
/// that never answers still stops at the end of the move's ONVIF timeout.
const PTZ_STOP_DEADLINE: Duration = Duration::from_secs(10);

pub struct Server {
    stop: Option<oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Why the server could not start.
#[derive(Debug)]
pub struct StartError {
    message: String,
    /// The listen address is already in use.
    pub address_in_use: bool,
}
impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl From<String> for StartError {
    fn from(message: String) -> Self {
        Self {
            message,
            address_in_use: false,
        }
    }
}

pub fn start(config: Config, sources: Sources) -> Result<Server, StartError> {
    start_with(config, sources, LIMITS)
}
fn start_with(config: Config, sources: Sources, limits: Limits) -> Result<Server, StartError> {
    crate::web_config::validate(&config).map_err(|e| e.to_string())?;
    let address = SocketAddr::new(config.bind, config.port);
    let listener = TcpListener::bind(address).map_err(|e| StartError {
        message: format!("Cannot listen for the LAN viewer on {address}: {e}"),
        address_in_use: e.kind() == std::io::ErrorKind::AddrInUse,
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "Cannot configure LAN listener".to_owned())?;
    let media = web_media::MediaManager::new(4, 4).map_err(|e| e.to_string())?;
    let app = Arc::new(App {
        config,
        sources,
        extra_hosts: std::env::var("ONVIF_WEB_ALLOWED_HOSTS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        media: Arc::new(media),
        capacity: Arc::new(Semaphore::new(16)),
        versions: std::sync::Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        ptz: Arc::new(PtzLeases::default()),
        ptz_support: PtzSupportCache::default(),
        logins: web_security::LoginThrottle::default(),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Cannot initialize LAN server runtime: {e}"))?;
    let listener = {
        let _guard = runtime.enter();
        tokio::net::TcpListener::from_std(listener)
            .map_err(|e| format!("Cannot start LAN listener: {e}"))?
    };
    let (stop, stopped) = oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("lan-web-server".into())
        .spawn(move || {
            runtime.block_on(async move {
                let router = Router::new()
                    .route("/", get(index))
                    .route("/style.css", get(style))
                    .route("/app.js", get(script))
                    .route("/api/cameras", get(cameras))
                    .route("/api/session", post(open_session))
                    .route("/api/session/{id}", delete(close_session))
                    .route("/api/session/{id}/heartbeat", post(heartbeat))
                    .route("/api/ptz", post(ptz))
                    .layer(middleware::from_fn_with_state(app.clone(), security))
                    .with_state(app.clone());
                let cleanup = app.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let expired: Vec<String> = {
                            let sources = cleanup.sources.read().unwrap().clone();
                            let sessions = cleanup.sessions.lock().await;
                            sessions
                                .iter()
                                .filter(|(_, session)| {
                                    session.last_seen.elapsed() > Duration::from_secs(35)
                                        || !sources.iter().any(|source| {
                                            same_web_source(source, &session.viewer.source)
                                        })
                                        || session._peer.is_closed()
                                        || session._stream.check().is_err()
                                })
                                .map(|(id, _)| id.clone())
                                .collect()
                        };
                        for id in expired {
                            remove_session(&cleanup, &id).await;
                        }
                    }
                });
                serve(listener, router, limits, stopped).await;
                // No request handler runs any more. Unlike `remove_session`, wait for
                // the cleanup: the runtime and its background tasks end with this
                // function, and dropping a moving camera's last command would leave it
                // moving until the camera's own timeout.
                let sessions: Vec<_> = app.sessions.lock().await.drain().collect();
                let _ = tokio::time::timeout(PTZ_STOP_DEADLINE, app.ptz.stop_all()).await;
                for (_, session) in sessions {
                    let _ = drop_blocking(session).await;
                }
            });
        })
        .map_err(|_| "Cannot start LAN server worker".to_owned())?;
    Ok(Server {
        stop: Some(stop),
        worker: Some(worker),
    })
}

/// Serves HTTP/1.1 until `stopped` resolves, then lets requests in progress finish for
/// up to `SHUTDOWN_GRACE` and drops the rest. Unlike `axum::serve`, this bounds how long
/// a client may take to send a request head and how many connections it may hold.
async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
    limits: Limits,
    mut stopped: oneshot::Receiver<()>,
) {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let clients = ClientConnections::default();
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    let mut connections = tokio::task::JoinSet::new();
    let graceful = GracefulShutdown::new();
    // Tells connections that have not started a request yet to close: unlike
    // connections serving one, they are not worth waiting for.
    let (stopping, stop_waiting) = tokio::sync::watch::channel(());
    loop {
        let permit = tokio::select! {
            permit = slots.clone().acquire_owned() => permit.expect("the semaphore is never closed"),
            _ = &mut stopped => break,
        };
        let (stream, remote) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => {
                    // For example EMFILE: back off rather than spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = &mut stopped => break,
        };
        let Some(client) = clients.open(remote.ip(), limits.max_connections_per_client) else {
            // Closing it releases its slot.
            continue;
        };
        let router = router.clone();
        // The client's address is used to throttle its failed logins.
        let service = hyper::service::service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(remote));
            router.clone().call(request)
        });
        let http = http.clone();
        let watcher = graceful.watcher();
        let mut stop_waiting = stop_waiting.clone();
        connections.spawn(async move {
            let _held = (permit, client);
            // Close connections that never send a request sooner than hyper's
            // header timeout would, which also covers later keep-alive requests.
            let mut first = [0; 1];
            tokio::select! {
                peeked = tokio::time::timeout(limits.first_request_timeout, stream.peek(&mut first)) => {
                    if !matches!(peeked, Ok(Ok(1..))) {
                        return;
                    }
                }
                _ = stop_waiting.changed() => return,
            }
            let _ = watcher
                .watch(http.serve_connection(TokioIo::new(stream), service))
                .await;
        });
        // Reap finished connections so the set does not grow without bound.
        while connections.try_join_next().is_some() {}
    }
    drop(listener);
    let _ = stopping.send(());
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown()).await;
    connections.shutdown().await;
}

async fn security(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let authority = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !web_security::allowed_host(authority, app.config.port, &app.extra_hosts) {
        return (StatusCode::BAD_REQUEST, "Invalid Host").into_response();
    }
    let auth = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let client = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |info| info.0.ip());
    // A request without credentials is how a browser asks for the login prompt, so
    // only attempts that supply credentials are counted and throttled.
    let login = match auth {
        Some(_) => app.logins.attempt(client, Instant::now(), || {
            web_security::authenticate(auth, &app.config.username, &app.config.password)
        }),
        None => Login::Denied {
            slow_down: Duration::ZERO,
        },
    };
    match login {
        Login::Allowed => {}
        Login::Wait(wait) => {
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, seconds.to_string())],
                format!("Too many failed sign-in attempts. Try again in {seconds} s."),
            )
                .into_response();
        }
        Login::Denied { slow_down } => {
            tokio::time::sleep(slow_down).await;
            return (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    "Basic realm=\"ONVIF LAN viewer\", charset=\"UTF-8\"",
                )],
                "Authentication required",
            )
                .into_response();
        }
    }
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok());
        if !web_security::same_origin(origin, authority) {
            return (StatusCode::FORBIDDEN, "Origin rejected").into_response();
        }
    }
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
        .headers_mut()
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, "default-src 'self'; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'".parse().unwrap());
    response
}
async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("../web/index.html"),
    )
}
async fn style() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/style.css"),
    )
}
async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
}
fn failure(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":message.into()})),
    )
        .into_response()
}
/// Pan/tilt support by profile token.
type PtzProfiles = HashMap<String, bool>;
/// A lookup that failed, for example because the camera was offline, is retried after
/// this long. A complete one is kept until the camera's configuration changes.
const PTZ_SUPPORT_RETRY: Duration = Duration::from_secs(30);
struct PtzSupport {
    source: Source,
    profiles: PtzProfiles,
    expires: Option<Instant>,
}
/// Remembers which profiles support pan/tilt, so listing cameras does not connect to
/// every camera on every call.
#[derive(Default)]
struct PtzSupportCache {
    known: std::sync::Mutex<HashMap<u64, PtzSupport>>,
    /// Lookups in progress, shared by concurrent calls.
    probing: std::sync::Mutex<HashMap<u64, (Source, Probe)>>,
}
/// A lookup's result: pan/tilt support, and whether every profile could be checked.
type Probe = Arc<tokio::sync::OnceCell<(PtzProfiles, bool)>>;
impl PtzSupportCache {
    fn get(&self, source: &Source, now: Instant) -> Option<PtzProfiles> {
        let cache = self.known.lock().unwrap();
        let entry = cache.get(&source.id)?;
        (same_web_source(&entry.source, source) && entry.expires.is_none_or(|at| now < at))
            .then(|| entry.profiles.clone())
    }
    fn store(&self, source: Source, profiles: PtzProfiles, complete: bool, now: Instant) {
        let expires = (!complete).then(|| now + PTZ_SUPPORT_RETRY);
        self.known.lock().unwrap().insert(
            source.id,
            PtzSupport {
                source,
                profiles,
                expires,
            },
        );
    }
    /// Forgets cameras that are no longer configured.
    fn retain(&self, sources: &[Source]) {
        let configured = |id: &u64| sources.iter().any(|source| source.id == *id);
        self.known.lock().unwrap().retain(|id, _| configured(id));
        self.probing.lock().unwrap().retain(|id, _| configured(id));
    }
    /// The lookup in progress for `source`, or a new one.
    fn probe(&self, source: &Source) -> Probe {
        let mut probing = self.probing.lock().unwrap();
        match probing.get(&source.id) {
            // A finished one is stale: `get` already found no usable result.
            Some((probed, probe)) if same_web_source(probed, source) && !probe.initialized() => {
                probe.clone()
            }
            _ => {
                let probe = Probe::default();
                probing.insert(source.id, (source.clone(), probe.clone()));
                probe
            }
        }
    }
    fn finish(&self, id: u64, probe: &Probe) {
        let mut probing = self.probing.lock().unwrap();
        if probing.get(&id).is_some_and(|(_, p)| Arc::ptr_eq(p, probe)) {
            probing.remove(&id);
        }
    }
}
/// Asks a camera which of its profiles support pan/tilt. The flag reports whether every
/// profile could be checked.
async fn probe_ptz(source: Source) -> (PtzProfiles, bool) {
    let Ok(camera) = onvif::connect(&source.address, &source.username, &source.password).await
    else {
        return (PtzProfiles::new(), false);
    };
    let mut profiles = PtzProfiles::new();
    let mut complete = true;
    for profile in &source.profiles {
        match camera.ptz_supported(&profile.token).await {
            Ok(supported) => {
                profiles.insert(profile.token.clone(), supported);
            }
            Err(_) => complete = false,
        }
    }
    (profiles, complete)
}
/// Pan/tilt support for each of `sources`, in order. Cameras missing from the cache
/// are probed concurrently, so one slow camera does not delay the others, and a camera
/// already being probed for another call is not probed again.
async fn ptz_support<P, F>(
    cache: &PtzSupportCache,
    sources: &[Source],
    probe: P,
) -> Vec<PtzProfiles>
where
    P: Fn(Source) -> F,
    F: Future<Output = (PtzProfiles, bool)> + Send + 'static,
{
    let now = Instant::now();
    let mut results: Vec<_> = sources.iter().map(|s| cache.get(s, now)).collect();
    let mut probes = tokio::task::JoinSet::new();
    for (index, source) in sources.iter().enumerate() {
        if results[index].is_none() {
            let shared = cache.probe(source);
            // Only runs if no other call is probing this camera. If that call is
            // cancelled, this one runs its own probe instead.
            let probe = probe(source.clone());
            probes.spawn(async move {
                let result = shared.get_or_init(|| probe).await.clone();
                (index, result, shared)
            });
        }
    }
    while let Some(probed) = probes.join_next().await {
        let Ok((index, (profiles, complete), shared)) = probed else {
            continue;
        };
        cache.finish(sources[index].id, &shared);
        cache.store(
            sources[index].clone(),
            profiles.clone(),
            complete,
            Instant::now(),
        );
        results[index] = Some(profiles);
    }
    results.into_iter().map(Option::unwrap_or_default).collect()
}
async fn cameras(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    let sources = app.sources.read().unwrap().clone();
    app.ptz_support.retain(&sources);
    let support = ptz_support(&app.ptz_support, &sources, probe_ptz).await;
    let result: Vec<_> = sources
        .iter()
        .zip(support)
        .map(|(source, support)| {
            let profiles: Vec<_> = source
                .profiles
                .iter()
                .map(|p| {
                    let ptz = support.get(&p.token).copied().unwrap_or(false);
                    json!({"token":p.token,"name":Source::profile_label(p),"ptz":ptz})
                })
                .collect();
            json!({"id":source.id,"name":source.name,"profiles":profiles})
        })
        .collect();
    Json(json!(result))
}
#[derive(Deserialize)]
struct Open {
    camera_id: u64,
    profile_token: String,
    offer: String,
}
async fn open_session(State(app): State<Arc<App>>, Json(body): Json<Open>) -> Response {
    if body.offer.len() > 128_000 {
        return failure("SDP offer is too large");
    }
    let Ok(permit) = app.capacity.clone().try_acquire_owned() else {
        return failure("The viewer limit has been reached");
    };
    let source = app
        .sources
        .read()
        .unwrap()
        .iter()
        .find(|s| {
            s.id == body.camera_id && s.profiles.iter().any(|p| p.token == body.profile_token)
        })
        .cloned();
    let Some(source) = source else {
        return failure("Camera or profile not found");
    };
    let camera = match onvif::connect(&source.address, &source.username, &source.password).await {
        Ok(c) => c,
        Err(e) => return failure(e.to_string()),
    };
    let uri = match camera.stream_uri(&body.profile_token).await {
        Ok(uri) => uri,
        Err(e) => return failure(e.to_string()),
    };
    let Ok(mut uri) = url::Url::parse(&uri) else {
        return failure("Camera returned an invalid stream URI");
    };
    if uri.set_password(None).is_err() || uri.set_username("").is_err() {
        return failure("Camera returned an invalid stream URI");
    }
    let uri = uri.to_string();
    let version = {
        let mut versions = app.versions.lock().unwrap();
        let entry = versions
            .entry(source.id)
            .or_insert_with(|| (source.clone(), uuid::Uuid::new_v4()));
        if !same_web_source(&entry.0, &source) {
            *entry = (source.clone(), uuid::Uuid::new_v4());
        }
        entry.1
    };
    let key = format!("{}:{}", version, body.profile_token);
    let manager = app.media.clone();
    let token = body.profile_token;
    let saved_source = source.clone();
    let result = tokio::task::spawn_blocking(move || {
        let stream = manager.open(
            &key,
            web_media::Request {
                uri,
                username: source.username,
                password: source.password,
            },
        )?;
        let (peer, answer) = stream.add_peer(&body.offer)?;
        Ok::<_, web_media::Error>((stream, peer, answer, permit))
    })
    .await;
    let (stream, peer, answer, permit) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(e)) => return failure(e.to_string()),
        Err(_) => return failure("Media worker failed"),
    };
    let id = uuid::Uuid::new_v4().to_string();
    if !app
        .sources
        .read()
        .unwrap()
        .iter()
        .any(|source| same_web_source(source, &saved_source))
    {
        drop_blocking((stream, peer, permit));
        return failure("Camera configuration changed while connecting");
    }
    app.sessions.lock().await.insert(
        id.clone(),
        Session {
            viewer: Viewer {
                source: saved_source,
                camera_id: body.camera_id,
                token,
            },
            last_seen: Instant::now(),
            _stream: stream,
            _peer: peer,
            _permit: permit,
        },
    );
    Json(json!({"id":id,"answer":answer})).into_response()
}
/// Drops `value` on a blocking worker thread. Dropping a `web_media` stream or peer
/// tears down GStreamer elements and can block for seconds, which would stall every
/// request on the server's single-threaded runtime.
fn drop_blocking<T: Send + 'static>(value: T) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || drop(value))
}
/// Removes a session and releases its resources in the background, so a slow camera
/// or media pipeline cannot hold up the caller (the cleanup loop or a DELETE request).
async fn remove_session(app: &App, id: &str) {
    let Some(session) = app.sessions.lock().await.remove(id) else {
        return;
    };
    let ptz = app.ptz.clone();
    let id = id.to_owned();
    // Stopping waits for the camera's pan/tilt slot, which a command to a slow camera
    // can hold for as long as the ONVIF request timeout.
    tokio::spawn(async move { ptz.stop_session(&id).await });
    drop_blocking(session);
}
async fn close_session(State(app): State<Arc<App>>, Path(id): Path<String>) -> StatusCode {
    remove_session(&app, &id).await;
    StatusCode::NO_CONTENT
}
async fn heartbeat(State(app): State<Arc<App>>, Path(id): Path<String>) -> StatusCode {
    if let Some(session) = app.sessions.lock().await.get_mut(&id) {
        session.last_seen = Instant::now();
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}
#[derive(Deserialize)]
struct Move {
    camera_id: u64,
    profile_token: String,
    session_id: String,
    x: f32,
    y: f32,
}
/// Checks that `viewer` may steer the requested camera profile and returns the camera's
/// current source.
fn ptz_source(
    viewer: Option<&Viewer>,
    sources: &[Source],
    body: &Move,
) -> Result<Source, &'static str> {
    let Some(viewer) =
        viewer.filter(|v| v.camera_id == body.camera_id && v.token == body.profile_token)
    else {
        return Err("Session not found");
    };
    let Some(source) = sources.iter().find(|s| s.id == body.camera_id) else {
        return Err("Camera not found");
    };
    if !same_web_source(source, &viewer.source) {
        return Err("Camera configuration changed");
    }
    Ok(source.clone())
}
async fn ptz(State(app): State<Arc<App>>, Json(body): Json<Move>) -> Response {
    // Copy the session's binding and release the sessions lock before talking to the
    // camera: the command can take a minute against a slow or offline camera, and holding
    // the lock would stall every other session's heartbeat, open, close and cleanup. If the
    // session is removed meanwhile, the PTZ lease expiry stops any movement it started.
    let viewer = app
        .sessions
        .lock()
        .await
        .get(&body.session_id)
        .map(|session| session.viewer.clone());
    let source = ptz_source(viewer.as_ref(), &app.sources.read().unwrap(), &body);
    let source = match source {
        Ok(source) => source,
        Err(e) => return failure(e),
    };
    match app
        .ptz
        .command(
            &source,
            &body.session_id,
            &body.profile_token,
            body.x,
            body.y,
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => failure(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn request(port: u16, request: String) -> String {
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    }
    #[test]
    fn native_profile_selection_does_not_invalidate_web_sessions() {
        let source = Source {
            id: 1,
            name: "Camera".into(),
            address: "http://camera".into(),
            username: "user".into(),
            password: "password".into(),
            model: String::new(),
            serial: String::new(),
            profiles: vec![onvif::Profile {
                token: "profile".into(),
                name: "Profile".into(),
                width: Some(640),
                height: Some(480),
                codec: Some("H264".into()),
                audio_codec: None,
            }],
            selected_profile: None,
            needs_credentials: false,
            invalid_address: false,
        };
        let mut changed = source.clone();
        changed.selected_profile = Some("profile".into());
        assert!(same_web_source(&source, &changed));
        changed.password = "new password".into();
        assert!(!same_web_source(&source, &changed));
        changed.password = source.password.clone();
        changed.profiles[0].token = "replacement".into();
        assert!(!same_web_source(&source, &changed));
    }

    #[test]
    fn ptz_requires_a_matching_session_and_unchanged_camera() {
        let source = Source {
            id: 1,
            name: "Camera".into(),
            address: "http://camera".into(),
            username: "user".into(),
            password: "password".into(),
            model: String::new(),
            serial: String::new(),
            profiles: vec![onvif::Profile {
                token: "profile".into(),
                name: "Profile".into(),
                width: None,
                height: None,
                codec: Some("H264".into()),
                audio_codec: None,
            }],
            selected_profile: None,
            needs_credentials: false,
            invalid_address: false,
        };
        let viewer = Viewer {
            source: source.clone(),
            camera_id: 1,
            token: "profile".into(),
        };
        let body = |camera_id, token: &str| Move {
            camera_id,
            profile_token: token.into(),
            session_id: "session".into(),
            x: 1.0,
            y: 0.0,
        };
        let sources = vec![source.clone()];
        let allowed = ptz_source(Some(&viewer), &sources, &body(1, "profile")).unwrap();
        assert!(same_web_source(&allowed, &source));
        assert_eq!(
            ptz_source(None, &sources, &body(1, "profile")).err(),
            Some("Session not found")
        );
        assert_eq!(
            ptz_source(Some(&viewer), &sources, &body(2, "profile")).err(),
            Some("Session not found")
        );
        assert_eq!(
            ptz_source(Some(&viewer), &sources, &body(1, "other")).err(),
            Some("Session not found")
        );
        assert_eq!(
            ptz_source(Some(&viewer), &[], &body(1, "profile")).err(),
            Some("Camera not found")
        );
        let mut changed = source;
        changed.address = "http://other-camera".into();
        assert_eq!(
            ptz_source(Some(&viewer), &[changed], &body(1, "profile")).err(),
            Some("Camera configuration changed")
        );
    }

    fn test_source(id: u64, address: String) -> Source {
        Source {
            id,
            name: format!("Camera {id}"),
            address,
            username: "user".into(),
            password: "password".into(),
            model: String::new(),
            serial: String::new(),
            profiles: vec![onvif::Profile {
                token: "profile".into(),
                name: "Profile".into(),
                width: None,
                height: None,
                codec: Some("H264".into()),
                audio_codec: None,
            }],
            selected_profile: None,
            needs_credentials: false,
            invalid_address: false,
        }
    }
    /// A camera address that accepts connections and closes each one after `delay`.
    fn slow_camera(delay: Duration) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = format!(
            "http://127.0.0.1:{}/onvif/device_service",
            listener.local_addr().unwrap().port()
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    drop(stream);
                });
            }
        });
        address
    }
    fn test_server(limits: Limits) -> (Server, u16) {
        test_server_with(limits, Vec::new())
    }
    fn test_server_with(limits: Limits, sources: Vec<Source>) -> (Server, u16) {
        let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let server = start_with(
            Config {
                enabled: true,
                bind: Ipv4Addr::LOCALHOST.into(),
                port,
                username: "user".into(),
                password: "pass".into(),
            },
            Arc::new(RwLock::new(sources)),
            limits,
        )
        .unwrap();
        (server, port)
    }
    fn authorized_get(port: u16) -> String {
        format!(
            "GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n"
        )
    }

    #[test]
    fn ptz_support_is_cached_until_the_camera_changes() {
        let cache = PtzSupportCache::default();
        let now = Instant::now();
        let source = test_source(1, "http://camera".into());
        let profiles = PtzProfiles::from([("profile".to_owned(), true)]);
        assert!(cache.get(&source, now).is_none());
        cache.store(source.clone(), profiles.clone(), true, now);
        assert_eq!(
            cache.get(&source, now + Duration::from_secs(3600)),
            Some(profiles.clone())
        );
        let mut changed = source.clone();
        changed.password = "new password".into();
        assert!(cache.get(&changed, now).is_none());
        // An incomplete lookup is retried later.
        cache.store(source.clone(), PtzProfiles::new(), false, now);
        assert!(cache.get(&source, now + Duration::from_secs(1)).is_some());
        assert!(cache.get(&source, now + PTZ_SUPPORT_RETRY).is_none());
        cache.store(source.clone(), profiles, true, now);
        cache.retain(&[]);
        assert!(cache.get(&source, now).is_none());
    }

    #[tokio::test]
    async fn ptz_support_probes_cameras_concurrently_and_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sources: Vec<_> = (1..=3)
            .map(|id| test_source(id, format!("http://camera-{id}")))
            .collect();
        let cache = PtzSupportCache::default();
        let probes = Arc::new(AtomicUsize::new(0));
        // Every probe waits for all the others, so this only finishes if they overlap.
        let barrier = Arc::new(tokio::sync::Barrier::new(sources.len()));
        let probe = |source: Source| {
            let probes = probes.clone();
            let barrier = barrier.clone();
            async move {
                probes.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                let supported = source.id != 2;
                (PtzProfiles::from([("profile".to_owned(), supported)]), true)
            }
        };
        let support =
            tokio::time::timeout(Duration::from_secs(5), ptz_support(&cache, &sources, probe))
                .await
                .expect("the cameras were probed one after another");
        let supported: Vec<_> = support.iter().map(|p| p["profile"]).collect();
        assert_eq!(supported, [true, false, true]);
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        let again = ptz_support(&cache, &sources, probe).await;
        assert_eq!(again, support);
        assert_eq!(probes.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn concurrent_calls_share_ptz_probes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sources: Vec<_> = (1..=2)
            .map(|id| test_source(id, format!("http://camera-{id}")))
            .collect();
        let cache = PtzSupportCache::default();
        let probes = Arc::new(AtomicUsize::new(0));
        let probe = |_: Source| {
            let probes = probes.clone();
            async move {
                probes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                (PtzProfiles::from([("profile".to_owned(), true)]), false)
            }
        };
        let (first, second) = tokio::join!(
            ptz_support(&cache, &sources, probe),
            ptz_support(&cache, &sources, probe)
        );
        assert_eq!(first, second);
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert!(cache.probing.lock().unwrap().is_empty());
    }

    #[test]
    fn stopping_lets_requests_in_progress_finish() {
        let camera = test_source(1, slow_camera(Duration::from_millis(1500)));
        let (server, port) = test_server_with(LIMITS, vec![camera]);
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        socket
            .write_all(
                format!(
                    "GET /api/cameras HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        // Stop while the request waits for the camera.
        std::thread::sleep(Duration::from_millis(300));
        let stopping = std::thread::spawn(move || drop(server));
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("Camera 1"));
        stopping.join().unwrap();
        // The listener is closed once the server has stopped.
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    }

    #[test]
    fn repeated_failed_logins_are_throttled() {
        let (server, port) = test_server(LIMITS);
        // user:wrong
        let wrong = format!(
            "GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjp3cm9uZw==\r\nConnection: close\r\n\r\n"
        );
        let anonymous =
            format!("GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        // Requests without credentials do not count.
        for _ in 0..10 {
            assert!(request(port, anonymous.clone()).starts_with("HTTP/1.1 401"));
        }
        for _ in 0..5 {
            assert!(request(port, wrong.clone()).starts_with("HTTP/1.1 401"));
        }
        // Even the right password is refused until the delay has passed.
        let refused = request(port, authorized_get(port));
        assert!(refused.starts_with("HTTP/1.1 429"), "{refused}");
        assert!(refused.contains("retry-after: 1\r\n"), "{refused}");
        std::thread::sleep(Duration::from_millis(1100));
        assert!(request(port, authorized_get(port)).starts_with("HTTP/1.1 200"));
        // A successful login clears the failures.
        assert!(request(port, wrong).starts_with("HTTP/1.1 401"));
        drop(server);
    }

    #[test]
    fn slow_request_heads_are_disconnected() {
        let (server, port) = test_server(Limits {
            first_request_timeout: Duration::from_millis(300),
            header_read_timeout: Duration::from_millis(300),
            ..LIMITS
        });
        let started = Instant::now();
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.write_all(b"GET /app.js HTTP/1.1\r\nHost: ").unwrap();
        let mut response = Vec::new();
        // The server closes the connection instead of waiting for the rest.
        let _ = socket.read_to_end(&mut response);
        assert!(started.elapsed() < Duration::from_secs(4));
        // An idle connection that never sends anything is closed as well.
        let started = Instant::now();
        let mut idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = idle.read_to_end(&mut response);
        assert!(started.elapsed() < Duration::from_secs(4));
        drop(server);
    }

    #[test]
    fn connections_must_start_a_request_sooner_than_they_must_finish_its_head() {
        let (server, port) = test_server(Limits {
            first_request_timeout: Duration::from_millis(200),
            header_read_timeout: Duration::from_millis(1500),
            ..LIMITS
        });
        let started = Instant::now();
        let mut idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = idle.read_to_end(&mut Vec::new());
        assert!(started.elapsed() < Duration::from_secs(1));
        // A request that has started gets the longer header timeout.
        let started = Instant::now();
        let mut slow = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        slow.write_all(b"GET /app.js HTTP/1.1\r\n").unwrap();
        let _ = slow.read_to_end(&mut Vec::new());
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(4));
        drop(server);
    }

    #[test]
    fn one_client_cannot_hold_every_connection() {
        let (server, port) = test_server(Limits {
            max_connections_per_client: 2,
            ..LIMITS
        });
        let _first = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _second = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        // A third connection from the same address is closed without an answer.
        let mut third = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        third
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = third.write_all(authorized_get(port).as_bytes());
        let mut response = Vec::new();
        let _ = third.read_to_end(&mut response);
        assert!(response.is_empty());
        // Another address is still served.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let response = runtime.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
            let mut stream = socket
                .connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
                .await
                .unwrap();
            stream
                .write_all(authorized_get(port).as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
                .await
                .unwrap()
                .unwrap();
            response
        });
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        // Stopping does not wait for connections that never sent a request.
        let stopping = Instant::now();
        drop(server);
        assert!(stopping.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn connections_beyond_the_limit_wait_for_a_free_slot() {
        let (server, port) = test_server(Limits {
            max_connections: 2,
            ..LIMITS
        });
        let first = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _second = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut third = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        third.write_all(authorized_get(port).as_bytes()).unwrap();
        third
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut response = Vec::new();
        assert!(third.read_to_end(&mut response).is_err() && response.is_empty());
        drop(first);
        third
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        third.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        drop(server);
    }

    #[test]
    fn listens_on_the_configured_address() {
        // Skip where IPv6 is unavailable.
        let Ok(probe) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) else {
            return;
        };
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let server = start(
            Config {
                enabled: true,
                bind: std::net::Ipv6Addr::LOCALHOST.into(),
                port,
                username: "user".into(),
                password: "pass".into(),
            },
            Arc::new(RwLock::new(Vec::new())),
        )
        .unwrap();
        let mut socket =
            std::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .write_all(
                format!(
                    "GET /app.js HTTP/1.1\r\nHost: [::1]:{port}\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        // Not on other addresses.
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
        drop(server);
    }

    #[test]
    fn listener_authenticates_assets_and_rejects_rebinding_and_cross_origin() {
        let (server, port) = test_server(LIMITS);
        let get = |host: String, auth: &str| {
            format!("GET /app.js HTTP/1.1\r\nHost: {host}\r\n{auth}Connection: close\r\n\r\n")
        };
        let host = format!("127.0.0.1:{port}");
        assert!(request(port, get(host.clone(), "")).starts_with("HTTP/1.1 401"));
        let response = request(
            port,
            get(host.clone(), "Authorization: Basic dXNlcjpwYXNz\r\n"),
        );
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("referrer-policy: no-referrer\r\n"));
        assert!(
            request(
                port,
                get(
                    format!("attacker.example:{port}"),
                    "Authorization: Basic dXNlcjpwYXNz\r\n"
                )
            )
            .starts_with("HTTP/1.1 400")
        );
        let cross = format!(
            "POST /api/session HTTP/1.1\r\nHost: {host}\r\nOrigin: http://attacker.example:{port}\r\nAuthorization: Basic dXNlcjpwYXNz\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        assert!(request(port, cross).starts_with("HTTP/1.1 403"));
        drop(server);
    }
}
