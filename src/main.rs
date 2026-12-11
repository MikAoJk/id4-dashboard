mod vw;

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env, io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, watch},
    task::{JoinError, JoinHandle},
};
use vw::{
    login,
    portal::{self, Portal, PortalError, Snapshot},
    session::{self, SessionStore},
};

const REFRESH_SECONDS: u64 = 600;

struct App {
    portal: Portal,
    sessions: SessionStore,
    port: u16,
    cache: Mutex<Cache>,
    login: Mutex<Login>,
}

#[derive(Default)]
struct Login {
    reply: LoginReply,
    pending: Option<PendingLogin>,
}

struct PendingLogin {
    cancel: watch::Sender<bool>,
    task: JoinHandle<io::Result<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum LoginState {
    Idle,
    Running,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Clone, Serialize)]
struct LoginReply {
    state: LoginState,
    message: &'static str,
}

impl Default for LoginReply {
    fn default() -> Self {
        Self {
            state: LoginState::Idle,
            message: "",
        }
    }
}

impl LoginReply {
    fn finished(result: Result<io::Result<()>, JoinError>) -> Self {
        let (state, message) = match result {
            Ok(Ok(())) => (LoginState::Ready, ""),
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => (
                LoginState::Cancelled,
                "Innloggingen ble avbrutt. Du kan logge inn igjen når du er klar.",
            ),
            Ok(Err(error)) => {
                eprintln!("VW browser sign-in failed: {error}");
                let message = match error.kind() {
                    io::ErrorKind::NotFound => {
                        "Fant ikke Chrome/Chromium eller Firefox. Installer nettleseren eller sett VW_BROWSER når du starter serveren."
                    }
                    io::ErrorKind::Unsupported => {
                        "Nettleserinnlogging krever Linux eller macOS med Chrome/Chromium eller Firefox."
                    }
                    io::ErrorKind::TimedOut => {
                        "Innloggingen tok for lang tid. Trykk Logg inn hos Volkswagen for å prøve igjen."
                    }
                    io::ErrorKind::PermissionDenied => {
                        "Innloggingen mangler tilgang. Kontroller at serveren kan starte nettleseren og skrive øktfilen i /tmp/id4."
                    }
                    _ => {
                        "Kunne ikke fullføre innloggingen. Kontroller nettleseren og filtilgangen til /tmp/id4. Se serverterminalen for detaljer."
                    }
                };
                (LoginState::Failed, message)
            }
            Err(_) => {
                eprintln!("VW browser sign-in task stopped unexpectedly.");
                (
                    LoginState::Failed,
                    "Innloggingen ble stoppet uventet. Prøv å logge inn igjen.",
                )
            }
        };
        Self { state, message }
    }
}

impl Login {
    fn start(&mut self, sessions: SessionStore, credentials: Option<login::Credentials>) {
        let (cancel, mut cancelled) = watch::channel(false);
        let automatic = credentials.is_some();
        let task = tokio::spawn(async move {
            login::authenticate(&sessions, credentials, async move {
                cancelled
                    .wait_for(|cancel| *cancel)
                    .await
                    .map(|_| ())
                    .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "Server stopped."))
            })
            .await
        });
        self.pending = Some(PendingLogin { cancel, task });
        self.reply = LoginReply {
            state: LoginState::Running,
            message: if automatic {
                "Sjekker den lagrede Volkswagen-økten. Logg inn i nettleservinduet hvis automatisk innlogging ikke fullføres, og fullfør eventuelle bekreftelser."
            } else {
                "Logg inn i det norske myVolkswagen-vinduet og fullfør eventuelle bekreftelser. Innloggingen oppdages automatisk og lagres i /tmp/id4. Samme innlogging brukes for alle kort."
            },
        };
    }

    async fn status(&mut self, cache: &Mutex<Cache>) -> LoginReply {
        if self.update().await {
            cache.lock().await.entries.clear();
        }
        self.reply.clone()
    }

    async fn update(&mut self) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.task.is_finished())
            && let Some(pending) = self.pending.take()
        {
            self.reply = LoginReply::finished(pending.task.await);
            if self.reply.state == LoginState::Ready {
                return true;
            }
        }
        false
    }

    async fn shutdown(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel.send_replace(true);
            self.reply = LoginReply::finished(pending.task.await);
        }
    }
}

#[derive(Default)]
struct Cache {
    cookie: Option<HeaderValue>,
    entries: HashMap<Option<String>, Cached>,
    rate_limit: Option<Cached>,
}

#[derive(Clone)]
struct Cached {
    expires: Instant,
    reply: Reply,
}

#[derive(Clone)]
struct Reply {
    status: StatusCode,
    body: Dashboard,
}

#[derive(Clone, Serialize)]
struct Dashboard {
    #[serde(flatten)]
    snapshot: Snapshot,
    checked_at: DateTime<Utc>,
    next_check_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    vin: Option<String>,
}

impl Reply {
    fn new(snapshot: Snapshot, status: StatusCode, cooldown: Option<u64>) -> Self {
        let checked_at = Utc::now();
        Self {
            status,
            body: Dashboard {
                snapshot,
                checked_at,
                next_check_at: cooldown
                    .map(|seconds| checked_at + chrono::Duration::seconds(seconds as i64)),
            },
        }
    }

    fn error(error: PortalError) -> Self {
        Self::new(
            Snapshot::message(error.code, error.message),
            error.status,
            None,
        )
    }
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sessions = SessionStore::new();
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, None) => {}
        (Some(command), None) if command == "login" => {
            login::run(&sessions).await?;
            return Ok(());
        }
        (Some(command), None) if command == "--help" || command == "-h" => {
            println!("Usage: cargo run -- [login]");
            println!("  login    Sign in directly with VW using a separate browser window.");
            println!("  no args  Start the local dashboard.");
            println!(
                "Sessions are stored only in {}. VW_BROWSER overrides the browser executable.",
                session::COOKIE_FILE
            );
            println!("Set VW_USERNAME and VW_PASSWORD for automatic dashboard sign-in on startup.");
            return Ok(());
        }
        _ => return Err("Usage: cargo run -- [login]".into()),
    }
    let port = match env::var("ID4_PORT") {
        Ok(value) => value.parse::<std::num::NonZeroU16>()?.get(),
        Err(env::VarError::NotPresent) => 8080,
        Err(error) => return Err(error.into()),
    };
    let app = Arc::new(App {
        portal: Portal::new()?,
        sessions,
        port,
        cache: Mutex::new(Cache::default()),
        login: Mutex::new(Login::default()),
    });
    let credentials = login::Credentials::from_env()?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    if let Some(credentials) = credentials {
        app.login
            .lock()
            .await
            .start(app.sessions.clone(), Some(credentials));
    }
    println!("ID.4-dashboard: http://127.0.0.1:{port}");
    let result = axum::serve(listener, router(app.clone()))
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                eprintln!("Could not install shutdown handler: {error}");
            }
        })
        .await;
    app.login.lock().await.shutdown().await;
    result?;
    Ok(())
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(async || Html(include_str!("../web/index.html"))))
        .route(
            "/styles.css",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/assets/styles.css"),
                )
            }),
        )
        .route(
            "/app.js",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/assets/app.js"),
                )
            }),
        )
        .route(
            "/web/8399.jpg",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "image/jpeg")],
                    include_bytes!("../web/assets/8399.jpg").as_slice(),
                )
            }),
        )
        .route("/api/login", get(login_status).post(start_login))
        .route("/api/dashboard", get(dashboard))
        .fallback(async || StatusCode::NOT_FOUND)
        .layer(middleware::from_fn_with_state(app.clone(), local_only))
        .with_state(app)
}

async fn local_only(
    State(app): State<Arc<App>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let allowed_hosts = [
        format!("127.0.0.1:{}", app.port),
        format!("localhost:{}", app.port),
    ];
    let host_ok = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| allowed_hosts.iter().any(|allowed| host == allowed));
    let origin_ok = match request.headers().get(header::ORIGIN) {
        Some(value) => value.to_str().is_ok_and(|origin| {
            allowed_hosts
                .iter()
                .any(|host| origin == format!("http://{host}"))
        }),
        None => request.method().is_safe(),
    };
    let cross_site = request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|value| value == "cross-site");
    let mut response = if host_ok && origin_ok && !cross_site {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    };
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ] {
        response.headers_mut().insert(
            header::HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    response
}

async fn login_status(State(app): State<Arc<App>>) -> Json<LoginReply> {
    Json(app.login.lock().await.status(&app.cache).await)
}

async fn start_login(State(app): State<Arc<App>>) -> (StatusCode, Json<LoginReply>) {
    let mut login = app.login.lock().await;
    login.status(&app.cache).await;
    if login.pending.is_none() {
        login.start(app.sessions.clone(), None);
    }
    (StatusCode::ACCEPTED, Json(login.reply.clone()))
}

async fn dashboard(
    State(app): State<Arc<App>>,
    selection: Result<Query<Selection>, QueryRejection>,
) -> Reply {
    let selection = match selection {
        Ok(Query(selection)) if selection.vin.as_deref().is_none_or(portal::valid_vin) => selection,
        _ => {
            return Reply::error(PortalError::new(
                StatusCode::BAD_REQUEST,
                "invalid_selection",
                "Ugyldig bilvalg. Velg en bil fra listen.",
            ));
        }
    };
    let cookie = match app.sessions.load().await {
        Ok(Some(cookie)) => cookie,
        Ok(None) => {
            return Reply::new(
                Snapshot::message(
                    "not_configured",
                    "Trykk Logg inn hos Volkswagen for å koble til gratis. Etter innlogging hentes bildata automatisk.",
                ),
                StatusCode::OK,
                None,
            );
        }
        Err(error) => {
            eprintln!("Session configuration error: {}", error.code);
            return Reply::error(error);
        }
    };
    let mut cache = app.cache.lock().await;
    if let Some(limited) = &cache.rate_limit
        && limited.expires > Instant::now()
    {
        return limited.reply.clone();
    }
    if cache.cookie.as_ref() != Some(&cookie) {
        cache.cookie = Some(cookie.clone());
        cache.entries.clear();
    }
    if let Some(cached) = cache.entries.get(&selection.vin)
        && cached.expires > Instant::now()
    {
        return cached.reply.clone();
    }
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        app.portal.snapshot(&cookie, selection.vin.as_deref()),
    )
    .await
    .unwrap_or_else(|_| {
        Err(PortalError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "Volkswagen svarte ikke innen tidsfristen. Vent og sjekk igjen.",
        ))
    });
    let (snapshot, status, cooldown) = match result {
        Ok(snapshot) => {
            let cooldown = snapshot.refresh_after.unwrap_or(REFRESH_SECONDS);
            (snapshot, StatusCode::OK, cooldown)
        }
        Err(error) => {
            eprintln!("VW access check failed: {}", error.code);
            let cooldown = if error.status == StatusCode::TOO_MANY_REQUESTS {
                error
                    .retry_after
                    .unwrap_or(REFRESH_SECONDS)
                    .clamp(REFRESH_SECONDS, 365 * 24 * 3600)
            } else {
                60
            };
            (
                Snapshot::message(error.code, error.message),
                error.status,
                cooldown,
            )
        }
    };
    let reply = Reply::new(snapshot, status, Some(cooldown));
    let cached = Cached {
        expires: Instant::now() + Duration::from_secs(cooldown),
        reply: reply.clone(),
    };
    if status == StatusCode::TOO_MANY_REQUESTS {
        cache.rate_limit = Some(cached.clone());
    }
    cache
        .entries
        .retain(|_, entry| entry.expires > Instant::now());
    cache.entries.insert(selection.vin, cached);
    reply
}

fn invalid_cookie() -> PortalError {
    PortalError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "invalid_session",
        "Den lagrede VW-økten er ugyldig. Trykk Logg inn hos Volkswagen for å lagre en ny økt i /tmp/id4.",
    )
}

fn parse_cookie(text: &str) -> Result<HeaderValue, PortalError> {
    let text = text.trim();
    let text = match text.split_once(':') {
        Some((name, value)) if name.eq_ignore_ascii_case("cookie") => value.trim(),
        _ => text,
    };
    if text.is_empty()
        || text.len() > 32_768
        || text.contains(['\r', '\n'])
        || !text.split(';').all(|pair| {
            pair.trim().split_once('=').is_some_and(|(key, _)| {
                !key.is_empty()
                    && key.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
                    })
            })
        })
    {
        return Err(invalid_cookie());
    }
    let mut cookie = HeaderValue::from_str(text).map_err(|_| invalid_cookie())?;
    cookie.set_sensitive(true);
    Ok(cookie)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn login_completion_clears_cached_results_but_preserves_rate_limits() {
        let cached = Cached {
            expires: Instant::now() + Duration::from_secs(REFRESH_SECONDS),
            reply: Reply::new(
                Snapshot::message("rate_limited", "fixture"),
                StatusCode::TOO_MANY_REQUESTS,
                Some(REFRESH_SECONDS),
            ),
        };
        let cache = Mutex::new(Cache {
            entries: HashMap::from([(None, cached.clone())]),
            rate_limit: Some(cached),
            ..Cache::default()
        });
        let (cancel, _) = watch::channel(false);
        let task = tokio::spawn(async { Ok(()) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let mut login = Login {
            pending: Some(PendingLogin { cancel, task }),
            ..Login::default()
        };
        let reply = login.status(&cache).await;
        assert!(reply.state == LoginState::Ready);
        assert!(reply.message.is_empty());
        assert!(login.pending.is_none());
        let cache = cache.lock().await;
        assert!(cache.entries.is_empty());
        assert!(cache.rate_limit.as_ref().unwrap().expires > Instant::now());
    }

    #[tokio::test]
    async fn login_failures_are_reported_without_private_details_and_can_be_retried() {
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::NotFound,
            io::ErrorKind::TimedOut,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Unsupported,
            io::ErrorKind::Interrupted,
        ] {
            let (cancel, _) = watch::channel(false);
            let task =
                tokio::spawn(async move { Err(io::Error::new(kind, "private-browser-details")) });
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            let mut login = Login {
                pending: Some(PendingLogin { cancel, task }),
                ..Login::default()
            };
            let reply = login.status(&Mutex::new(Cache::default())).await;
            assert!(
                reply.state
                    == if kind == io::ErrorKind::Interrupted {
                        LoginState::Cancelled
                    } else {
                        LoginState::Failed
                    }
            );
            assert!(!reply.message.is_empty());
            assert!(!reply.message.contains("private-browser-details"));
            assert!(login.pending.is_none());
        }
    }

    #[tokio::test]
    async fn server_shutdown_cancels_and_joins_the_login_task() {
        let (cancel, mut cancelled) = watch::channel(false);
        let task = tokio::spawn(async move {
            cancelled.wait_for(|cancel| *cancel).await.unwrap();
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        });
        let mut login = Login {
            pending: Some(PendingLogin { cancel, task }),
            ..Login::default()
        };
        tokio::time::timeout(Duration::from_secs(1), login.shutdown())
            .await
            .unwrap();
        assert!(login.pending.is_none());
        assert!(login.reply.state == LoginState::Cancelled);
    }

    #[tokio::test]
    async fn website_login_reports_progress_without_starting_duplicate_jobs() {
        let sessions = SessionStore::fixture();
        let login_sessions = sessions.clone();
        let (complete, completion) = tokio::sync::oneshot::channel();
        let (cancel, _) = watch::channel(false);
        let task = tokio::spawn(async move {
            completion.await.unwrap();
            login_sessions
                .save(&parse_cookie("session=fixture; csrf_token=token").unwrap())
                .await
        });
        let task_id = task.id();
        let upstream = Router::new().fallback(|request: axum::extract::Request| async move {
            assert_eq!(
                request.headers()[header::COOKIE],
                "session=fixture; csrf_token=token"
            );
            Json(serde_json::json!({"relations": []}))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = listener.local_addr().unwrap();
        let upstream_server =
            tokio::spawn(async { axum::serve(listener, upstream).await.unwrap() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Arc::new(App {
            portal: Portal::fixture(format!("http://{upstream_address}")),
            sessions,
            port,
            cache: Mutex::new(Cache::default()),
            login: Mutex::new(Login {
                reply: LoginReply {
                    state: LoginState::Running,
                    message: "fixture login",
                },
                pending: Some(PendingLogin { cancel, task }),
            }),
        });
        let served = app.clone();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(served)).await.unwrap() });
        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        for _ in 0..2 {
            let response = client
                .post(format!("{base}/api/login"))
                .header(header::ORIGIN, &base)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["state"], "running");
            assert_eq!(body.as_object().unwrap().len(), 2);
            assert_eq!(
                app.login.lock().await.pending.as_ref().unwrap().task.id(),
                task_id
            );
        }
        complete.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let response = client
                    .get(format!("{base}/api/login"))
                    .send()
                    .await
                    .unwrap();
                let body: serde_json::Value =
                    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
                if body["state"] == "ready" {
                    assert_eq!(body["message"], "");
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let response = client
            .get(format!("{base}/api/dashboard"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["state"], "no_vehicles");
        server.abort();
        upstream_server.abort();
    }

    #[test]
    fn cookie_parser_rejects_empty_multiline_and_header_injection() {
        for value in ["", "not-a-cookie", "a=b\r\nHost: example.com", "a=b\nc=d"] {
            assert!(parse_cookie(value).is_err());
        }
        let cookie = parse_cookie("Cookie: session=fixture; other=value\n").unwrap();
        assert_eq!(cookie, "session=fixture; other=value");
        assert!(cookie.is_sensitive());
        assert!(parse_cookie("session=fixture; empty=").is_ok());
    }

    #[tokio::test]
    async fn caching_rotation_and_rate_limits_use_file_sessions() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let fixture = Router::new().fallback(move |request: axum::extract::Request| {
            observed.fetch_add(1, Ordering::SeqCst);
            async move {
                if request.headers()[header::COOKIE] == "session=limited; csrf_token=token" {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "3600")],
                    )
                        .into_response();
                }
                Json(serde_json::json!({"relations": []})).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sessions = SessionStore::fixture();
        sessions
            .save(&parse_cookie("session=fixture; csrf_token=token").unwrap())
            .await
            .unwrap();
        let app = Arc::new(App {
            portal: Portal::fixture(format!("http://127.0.0.1:{port}")),
            sessions,
            port,
            cache: Mutex::new(Cache::default()),
            login: Mutex::new(Login::default()),
        });
        let server = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
        let check = || dashboard(State(app.clone()), Ok(Query(Selection { vin: None })));
        let initial = check().await;
        assert_eq!(initial.body.snapshot.state, "no_vehicles");
        assert_eq!(
            (initial.body.next_check_at.unwrap() - initial.body.checked_at).num_seconds(),
            600
        );
        assert_eq!(check().await.body.snapshot.state, "no_vehicles");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        app.cache
            .lock()
            .await
            .entries
            .get_mut(&None)
            .unwrap()
            .expires = Instant::now();
        assert_eq!(check().await.body.snapshot.state, "no_vehicles");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        app.sessions
            .save(&parse_cookie("session=rotated; csrf_token=token").unwrap())
            .await
            .unwrap();
        assert_eq!(check().await.body.snapshot.state, "no_vehicles");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        app.sessions
            .save(&parse_cookie("session=limited; csrf_token=token").unwrap())
            .await
            .unwrap();
        let limited = check().await;
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(
            (limited.body.next_check_at.unwrap() - limited.body.checked_at).num_seconds() >= 3600
        );
        app.sessions
            .save(&parse_cookie("session=new; csrf_token=token").unwrap())
            .await
            .unwrap();
        assert_eq!(check().await.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn local_routes_serve_only_public_assets_and_reject_foreign_origins() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Arc::new(App {
            portal: Portal::new().unwrap(),
            sessions: SessionStore::fixture(),
            port,
            cache: Mutex::new(Cache::default()),
            login: Mutex::new(Login::default()),
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router(app)).await.unwrap();
        });
        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        let response = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(response.headers().contains_key("content-security-policy"));
        let html = response.text().await.unwrap();
        assert!(html.contains("lang=\"nb\""));
        assert!(html.contains("<button id=\"login\" type=\"button\" hidden>"));
        assert!(!html.contains("id=\"refresh\""));
        assert!(html.contains("id=\"refresh-status\""));
        assert!(!html.contains("Oppdateres automatisk hvert 10. minutt"));
        assert!(html.contains("rel=\"icon\" href=\"/web/8399.jpg\""));
        assert!(html.contains("src=\"/web/8399.jpg\""));
        assert!(html.contains("Kj&oslash;ret&oslash;y Helserapport"));
        assert!(html.contains("id=\"health-summary\""));
        assert!(!html.contains("id=\"lock-status\""));
        assert!(!html.contains("id=\"health-login\""));
        assert!(!html.contains("id=\"health-refresh\""));
        let response = client
            .get(format!("{base}/web/8399.jpg"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            include_bytes!("../web/assets/8399.jpg").as_slice()
        );
        let response = client
            .get(format!("{base}/api/dashboard"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["state"], "not_configured");
        assert_eq!(body["telemetry"], serde_json::Value::Null);
        assert!(body["report"].is_null());
        let response = client
            .get(format!("{base}/api/login"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["state"], "idle");
        assert_eq!(
            client
                .post(format!("{base}/api/login"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        for (name, value) in [
            ("origin", "https://attacker.example"),
            ("origin", "null"),
            ("host", "attacker.example"),
            ("sec-fetch-site", "cross-site"),
        ] {
            let mut request = client.post(format!("{base}/api/login")).header(name, value);
            if name != "origin" {
                request = request.header(header::ORIGIN, &base);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        for path in [
            session::COOKIE_FILE,
            "/vw-connect-no.cookie",
            "/.secrets/vw-session.cookie",
            "/.secrets/vw-connect.cookie",
            "/.secrets/vw-connect-no.cookie",
            "/Cargo.toml",
            "/src/main.rs",
            "/login.html",
            "/connect-login.html",
            "/api/health-report",
            "/api/health-report/login",
        ] {
            assert_eq!(
                client
                    .get(format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        for (name, value) in [
            ("host", "attacker.example"),
            ("origin", "https://attacker.example"),
            ("sec-fetch-site", "cross-site"),
        ] {
            assert_eq!(
                client
                    .get(&base)
                    .header(name, value)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            client
                .get(format!("{base}/api/dashboard?vin=invalid"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        server.abort();
    }
}
