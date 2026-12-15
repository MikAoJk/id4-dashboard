#[cfg(target_os = "linux")]
mod snap;

use super::unix::{
    LoginBrowser, MAX_MESSAGE, cancelled, cookie_header, login_profile, stop_browser,
};
use axum::http::HeaderValue;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    io,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpStream,
    process::Child,
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

pub(super) struct Browser {
    child: Child,
    bidi: BiDi,
    diagnostics: JoinHandle<io::Result<u64>>,
    completion_context: String,
    login_context: String,
    completion_url: String,
    profile: TempDir,
}

struct BiDi {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

#[derive(Deserialize)]
struct Contexts {
    contexts: Vec<Context>,
}

#[derive(Deserialize)]
struct Context {
    context: String,
    url: String,
}

#[derive(Deserialize)]
struct Cookies {
    cookies: Vec<Cookie>,
}

#[derive(Deserialize)]
struct Cookie {
    name: String,
    value: BytesValue,
    domain: String,
    path: String,
    secure: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
enum BytesValue {
    String(String),
    Base64(String),
}

impl Browser {
    pub(super) async fn open(mut command: Command, base: &str) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let (profile, completion_url) =
            login_profile(snap::profile_root(command.get_program())?.as_deref())?;
        #[cfg(not(target_os = "linux"))]
        let (profile, completion_url) = login_profile(None)?;

        command
            .args(["--no-remote", "--remote-debugging-port", "0", "--profile"])
            .arg(profile.path())
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    "Could not start Firefox. Check VW_BROWSER and your desktop session.",
                )
            })?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let connected = timeout_at(deadline, async {
            let stderr = child.stderr.take().ok_or_else(protocol_error)?;
            let mut reader = BufReader::new(stderr);
            let endpoint = read_endpoint(&mut reader).await?;
            let bidi = BiDi::connect(endpoint.as_str()).await?;
            Ok::<_, io::Error>((bidi, reader))
        })
        .await
        .unwrap_or_else(|_| Err(startup_timeout()));
        let (bidi, mut reader) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                if let Err(cleanup) = stop_browser(&mut child).await {
                    eprintln!(
                        "Could not stop the Firefox sign-in instance: {:?}.",
                        cleanup.kind()
                    );
                }
                if let Err(cleanup) = profile.close() {
                    eprintln!(
                        "Could not remove the Firefox sign-in profile: {:?}.",
                        cleanup.kind()
                    );
                }
                return Err(error);
            }
        };
        let diagnostics =
            tokio::spawn(async move { tokio::io::copy(&mut reader, &mut tokio::io::sink()).await });
        let mut browser = Self {
            child,
            bidi,
            diagnostics,
            completion_context: String::new(),
            login_context: String::new(),
            completion_url,
            profile,
        };
        let opened = timeout_at(deadline, browser.navigate(base))
            .await
            .unwrap_or_else(|_| Err(startup_timeout()));
        if let Err(error) = opened {
            if let Err(cleanup) = browser.close().await {
                eprintln!("Could not clean up Firefox sign-in: {:?}.", cleanup.kind());
            }
            return Err(error);
        }
        Ok(browser)
    }

    async fn navigate(&mut self, base: &str) -> io::Result<()> {
        let session = self
            .bidi
            .command(
                "session.new",
                json!({"capabilities": {"alwaysMatch": {
                    "browserName": "firefox",
                    "acceptInsecureCerts": false
                }}}),
            )
            .await?;
        if session
            .get("sessionId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
            || session["capabilities"]["browserName"] != "firefox"
            || session["capabilities"]["acceptInsecureCerts"] != false
        {
            return Err(protocol_error());
        }
        let contexts = self.contexts().await?;
        self.completion_context = match contexts.first() {
            Some(context) if !context.context.is_empty() => context.context.clone(),
            Some(_) => return Err(protocol_error()),
            None => self.create_context().await?,
        };
        self.bidi
            .command(
                "browsingContext.navigate",
                json!({
                    "context": self.completion_context,
                    "url": self.completion_url,
                    "wait": "none"
                }),
            )
            .await?;
        self.login_context = self.create_context().await?;
        self.bidi
            .command(
                "browsingContext.navigate",
                json!({"context": self.login_context, "url": base, "wait": "none"}),
            )
            .await?;
        Ok(())
    }

    async fn create_context(&mut self) -> io::Result<String> {
        self.bidi
            .command("browsingContext.create", json!({"type": "tab"}))
            .await?
            .get("context")
            .and_then(Value::as_str)
            .filter(|context| !context.is_empty())
            .map(str::to_owned)
            .ok_or_else(protocol_error)
    }

    async fn contexts(&mut self) -> io::Result<Vec<Context>> {
        let result = self
            .bidi
            .command("browsingContext.getTree", json!({"maxDepth": 0}))
            .await?;
        let contexts: Contexts = serde_json::from_value(result).map_err(|_| protocol_error())?;
        Ok(contexts.contexts)
    }
}

impl LoginBrowser for Browser {
    async fn portal_url(&mut self) -> io::Result<String> {
        if self.child.try_wait()?.is_some() {
            return Err(cancelled());
        }
        let contexts = self.contexts().await?;
        let completion = contexts
            .iter()
            .find(|context| context.context == self.completion_context)
            .ok_or_else(cancelled)?;
        if completion.url == format!("{}#cancel", self.completion_url) {
            return Err(cancelled());
        }
        contexts
            .into_iter()
            .find(|context| context.context == self.login_context)
            .map(|context| context.url)
            .ok_or_else(cancelled)
    }

    async fn check_cancelled(&mut self) -> io::Result<()> {
        self.portal_url().await.map(|_| ())
    }

    async fn submit_credentials(&mut self, expression: String) -> io::Result<bool> {
        let result = self
            .bidi
            .command(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": {"context": self.login_context},
                    "awaitPromise": false
                }),
            )
            .await?;
        result["result"]["value"]
            .as_bool()
            .ok_or_else(protocol_error)
    }

    async fn cookies(&mut self, urls: Vec<String>) -> io::Result<Option<HeaderValue>> {
        let result = self
            .bidi
            .command(
                "storage.getCookies",
                json!({"partition": {"type": "context", "context": self.login_context}}),
            )
            .await?;
        scoped_cookies(result, &urls)
    }

    async fn close(mut self) -> io::Result<()> {
        let status = self.child.try_wait();
        if matches!(status, Ok(None)) {
            let closing = timeout(
                Duration::from_secs(3),
                self.bidi.command("browser.close", json!({})),
            )
            .await;
            if !matches!(closing, Ok(Ok(_))) {
                eprintln!(
                    "Firefox did not confirm sign-in browser shutdown; waiting for it to exit."
                );
            }
        }
        let stopped = stop_browser(&mut self.child).await;
        let drained = match timeout(Duration::from_secs(3), &mut self.diagnostics).await {
            Ok(Ok(Ok(_))) => Ok(()),
            Ok(_) => Err(io::Error::other(
                "Could not finish reading Firefox diagnostics.",
            )),
            Err(_) => {
                self.diagnostics.abort();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Firefox diagnostics did not close after sign-in.",
                ))
            }
        };
        let removed = self.profile.close();
        status?;
        stopped?;
        drained?;
        removed
    }
}

impl BiDi {
    async fn connect(endpoint: &str) -> io::Result<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE as usize))
            .max_frame_size(Some(MAX_MESSAGE as usize));
        let (socket, _) = connect_async_with_config(endpoint, Some(config), false)
            .await
            .map_err(|_| protocol_error())?;
        Ok(Self { socket, next_id: 0 })
    }

    async fn command(&mut self, method: &str, params: Value) -> io::Result<Value> {
        timeout(Duration::from_secs(20), self.exchange(method, params))
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Firefox did not answer the sign-in command. Update the browser and try again.",
                ))
            })
    }

    async fn exchange(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.next_id += 1;
        let request = json!({"id": self.next_id, "method": method, "params": params});
        let text = serde_json::to_string(&request).map_err(|_| protocol_error())?;
        if text.len() as u64 > MAX_MESSAGE {
            return Err(protocol_error());
        }
        self.socket
            .send(Message::Text(text.into()))
            .await
            .map_err(|_| protocol_error())?;
        loop {
            let message = self
                .socket
                .next()
                .await
                .ok_or_else(connection_closed)?
                .map_err(|_| protocol_error())?;
            let text = match message {
                Message::Text(text) => text,
                Message::Ping(bytes) => {
                    self.socket
                        .send(Message::Pong(bytes))
                        .await
                        .map_err(|_| protocol_error())?;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => return Err(connection_closed()),
                _ => return Err(protocol_error()),
            };
            let response: Value = serde_json::from_str(&text).map_err(|_| protocol_error())?;
            let kind = response.get("type").and_then(Value::as_str);
            if kind == Some("event")
                && response.get("method").is_some_and(Value::is_string)
                && response.get("params").is_some_and(Value::is_object)
            {
                continue;
            }
            let id = response
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(protocol_error)?;
            if !matches!(kind, Some("success" | "error")) {
                return Err(protocol_error());
            }
            if id != self.next_id {
                continue;
            }
            if kind == Some("error") {
                return Err(match response.get("error").and_then(Value::as_str) {
                    Some("no such frame" | "invalid session id") => cancelled(),
                    _ => protocol_error(),
                });
            }
            return response
                .get("result")
                .filter(|result| result.is_object())
                .cloned()
                .ok_or_else(protocol_error);
        }
    }
}

async fn read_endpoint(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Url> {
    loop {
        let mut line = Vec::new();
        (&mut *reader)
            .take(4097)
            .read_until(b'\n', &mut line)
            .await?;
        if line.is_empty() {
            return Err(connection_closed());
        }
        if line.len() > 4096 {
            return Err(protocol_error());
        }
        let line = std::str::from_utf8(&line).map_err(|_| protocol_error())?;
        let Some(endpoint) = line.trim().strip_prefix("WebDriver BiDi listening on ") else {
            continue;
        };
        let mut endpoint = Url::parse(endpoint).map_err(|_| protocol_error())?;
        if endpoint.scheme() != "ws"
            || endpoint.host_str() != Some("127.0.0.1")
            || endpoint.port().is_none_or(|port| port == 0)
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !matches!(endpoint.path(), "" | "/" | "/session")
        {
            return Err(protocol_error());
        }
        endpoint.set_path("/session");
        return Ok(endpoint);
    }
}

fn scoped_cookies(result: Value, urls: &[String]) -> io::Result<Option<HeaderValue>> {
    let urls: Vec<Url> = urls
        .iter()
        .map(|url| Url::parse(url).map_err(|_| protocol_error()))
        .collect::<io::Result<_>>()?;
    let cookies: Cookies = serde_json::from_value(result).map_err(|_| protocol_error())?;
    let mut cookies: Vec<Cookie> = cookies
        .cookies
        .into_iter()
        .filter(|cookie| urls.iter().any(|url| cookie.matches(url)))
        .collect();
    cookies.sort_by_key(|cookie| Reverse(cookie.path.len()));
    let cookies = cookies
        .into_iter()
        .map(|cookie| {
            let value = match cookie.value {
                BytesValue::String(value) => value,
                BytesValue::Base64(value) => {
                    String::from_utf8(STANDARD.decode(value).map_err(|_| protocol_error())?)
                        .map_err(|_| protocol_error())?
                }
            };
            Ok(json!({"name": cookie.name, "value": value}))
        })
        .collect::<io::Result<Vec<_>>>()?;
    cookie_header(json!({"cookies": cookies}))
}

impl Cookie {
    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let domain_matches = match self.domain.strip_prefix('.') {
            Some(domain) => {
                host.eq_ignore_ascii_case(domain)
                    || host
                        .to_ascii_lowercase()
                        .ends_with(&format!(".{}", domain.to_ascii_lowercase()))
            }
            None => host.eq_ignore_ascii_case(&self.domain),
        };
        let path_matches = url.path() == self.path
            || (url.path().starts_with(&self.path)
                && (self.path.ends_with('/')
                    || url.path().as_bytes().get(self.path.len()) == Some(&b'/')));
        domain_matches && path_matches && (!self.secure || url.scheme() == "https")
    }
}

fn protocol_error() -> io::Error {
    io::Error::other(
        "Firefox returned an unexpected sign-in response. Update Firefox and try again.",
    )
}

fn startup_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Firefox did not open the sign-in page. Update Firefox and check your desktop session.",
    )
}

fn connection_closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "Firefox closed the sign-in connection.",
    )
}

#[cfg(test)]
mod tests {
    use super::super::unix::{FIREFOX_NAMES, authenticated_cookie, complete_login, find_browser};
    use super::*;
    use crate::vw::{
        portal::{CONNECT_PATH, MYVOLKSWAGEN_PATH, Portal, VEHICLES_PATH},
        session::SessionStore,
    };
    use axum::{
        Json, Router,
        http::{HeaderValue as HttpHeaderValue, header},
        response::{Html, IntoResponse},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio_tungstenite::accept_async;

    fn cookie(name: &str, domain: &str, path: &str, secure: bool) -> Value {
        json!({
            "name": name,
            "value": {"type": "string", "value": "fixture"},
            "domain": domain, "path": path, "secure": secure, "httpOnly": true
        })
    }

    #[test]
    fn firefox_cookies_preserve_scopes_binary_values_and_sensitive_headers() {
        let urls = vec![
            format!("https://www.volkswagen.no{VEHICLES_PATH}"),
            format!("https://www.volkswagen.no{CONNECT_PATH}"),
        ];
        let mut encoded = cookie("session", "www.volkswagen.no", "/", true);
        encoded["value"] = json!({"type": "base64", "value": STANDARD.encode("fixture==")});
        let result = json!({"cookies": [
            encoded,
            cookie("csrf_token", ".volkswagen.no", "/app/authproxy", true),
            cookie("wrong_domain", "volkswagen.no", "/", false),
            cookie("attacker", ".volkswagen.no.attacker.invalid", "/", false),
            cookie("wrong_path", "www.volkswagen.no", "/app/authproxy-extra", false),
            cookie("unrelated", "www.volkswagen.no", "/unrelated", false),
        ]});
        let header = scoped_cookies(result, &urls).unwrap().unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header, "csrf_token=fixture; session=fixture==");
        assert!(
            scoped_cookies(
                json!({"cookies": [
                    cookie("secure", "www.volkswagen.no", "/", true)
                ]}),
                &["http://www.volkswagen.no/".to_owned()]
            )
            .unwrap()
            .is_none()
        );
        for result in [
            json!({}),
            json!({"cookies": [{
                "name": "private-details", "domain": "www.volkswagen.no", "path": "/",
                "secure": true, "value": {"type": "base64", "value": "!"}
            }]}),
            json!({"cookies": [{
                "name": "invalid:name", "domain": "www.volkswagen.no", "path": "/",
                "secure": true, "value": {"type": "string", "value": "private-details"}
            }]}),
        ] {
            assert!(
                !scoped_cookies(result, &urls)
                    .unwrap_err()
                    .to_string()
                    .contains("private-details")
            );
        }
    }

    #[tokio::test]
    async fn firefox_endpoint_discovery_is_local_bounded_and_redacted() {
        let mut reader = BufReader::new(
            &b"startup diagnostics\nWebDriver BiDi listening on ws://127.0.0.1:12345\n"[..],
        );
        assert_eq!(
            read_endpoint(&mut reader).await.unwrap().as_str(),
            "ws://127.0.0.1:12345/session"
        );
        for endpoint in [
            "ws://attacker.invalid:12345",
            "wss://127.0.0.1:12345",
            "ws://private-details@127.0.0.1:12345",
            "ws://127.0.0.1:12345/?private-details",
            "ws://127.0.0.1:12345/#private-details",
            "ws://127.0.0.1:0",
            "ws://127.0.0.1:12345/unrelated",
        ] {
            let text = format!("WebDriver BiDi listening on {endpoint}\n");
            let error = read_endpoint(&mut BufReader::new(text.as_bytes()))
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private-details"));
        }
        assert!(
            read_endpoint(&mut BufReader::new(&vec![b'x'; 4097][..]))
                .await
                .is_err()
        );
        assert!(read_endpoint(&mut BufReader::new(&b""[..])).await.is_err());
    }

    async fn protocol_response(messages: Vec<Message>) -> io::Result<Value> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/session", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["id"], 1);
            assert_eq!(request["method"], "Fixture.command");
            for message in messages {
                if socket.send(message).await.is_err() {
                    break;
                }
            }
        });
        let mut bidi = BiDi::connect(&endpoint).await.unwrap();
        let result = bidi.command("Fixture.command", json!({})).await;
        drop(bidi);
        server.await.unwrap();
        result
    }

    #[tokio::test]
    async fn firefox_protocol_handles_events_bounds_and_redacted_errors() {
        let result = protocol_response(vec![
            Message::Text(
                json!({"type": "event", "method": "Fixture.event", "params": {}})
                    .to_string()
                    .into(),
            ),
            Message::Ping(vec![1, 2].into()),
            Message::Text(
                json!({"type": "success", "id": 1, "result": {"ok": true}})
                    .to_string()
                    .into(),
            ),
        ])
        .await
        .unwrap();
        assert_eq!(result["ok"], true);
        for message in [
            Message::Text(json!({"type": "error", "id": 1, "error": "unknown error", "message": "private-details"}).to_string().into()),
            Message::Text("private-details".into()),
            Message::Text(json!({"type": "success", "id": 1}).to_string().into()),
            Message::Text("x".repeat(MAX_MESSAGE as usize + 1).into()),
            Message::Binary(b"private-details".to_vec().into()),
            Message::Close(None),
        ] {
            let error = protocol_response(vec![message]).await.unwrap_err();
            assert!(!error.to_string().contains("private-details"));
        }
    }

    async fn return_to_portal(browser: &mut Browser, base: &str) {
        browser
            .bidi
            .command(
                "browsingContext.navigate",
                json!({
                    "context": browser.login_context,
                    "url": format!("{base}{MYVOLKSWAGEN_PATH}"), "wait": "complete"
                }),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires installed Firefox"]
    async fn firefox_login_captures_http_only_scoped_cookies_and_cleans_up() {
        let checks = Arc::new(AtomicUsize::new(0));
        let fixture = Router::new()
            .route(
                "/start",
                get(|| async {
                    let mut response = Html("Sign in fixture").into_response();
                    for cookie in [
                        "session=fixture; HttpOnly; Path=/",
                        "csrf_token=token; HttpOnly; Path=/app/authproxy",
                        "connect=fixture; HttpOnly; Path=/app/authproxy/vwag-weconnect/proxy/",
                        "unrelated=private-details; HttpOnly; Path=/unrelated",
                    ] {
                        response
                            .headers_mut()
                            .append(header::SET_COOKIE, HttpHeaderValue::from_static(cookie));
                    }
                    response
                }),
            )
            .route(
                MYVOLKSWAGEN_PATH,
                get(|| async { Html("Signed in fixture") }),
            )
            .route(
                VEHICLES_PATH,
                get({
                    let checks = checks.clone();
                    move |request: axum::extract::Request| {
                        checks.fetch_add(1, Ordering::SeqCst);
                        async move {
                            let cookie = request.headers()[header::COOKIE].to_str().unwrap();
                            assert!(cookie.contains("session=fixture"));
                            assert!(cookie.contains("csrf_token=token"));
                            assert!(cookie.contains("connect=fixture"));
                            assert!(!cookie.contains("unrelated"));
                            Json(json!({"relations": []}))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
        let portal = Portal::fixture(base.clone());
        let mut command = find_browser(FIREFOX_NAMES.iter().copied()).unwrap();
        command.arg("--headless");
        let mut browser = Browser::open(command, &format!("{base}/start"))
            .await
            .unwrap();
        let profile = browser.profile.path().to_owned();
        assert_ne!(browser.completion_context, browser.login_context);
        timeout(Duration::from_secs(10), async {
            loop {
                if browser
                    .cookies(vec![format!("{base}{VEHICLES_PATH}")])
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            timeout(
                Duration::from_millis(200),
                authenticated_cookie(&mut browser, &portal, &base, None)
            )
            .await
            .is_err()
        );
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        return_to_portal(&mut browser, &base).await;
        let cookie = timeout(
            Duration::from_secs(10),
            complete_login(browser, &portal, &base, None, std::future::pending()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(cookie.is_sensitive());
        assert!(!profile.exists());
        let sessions = SessionStore::fixture();
        sessions.save(&cookie).await.unwrap();
        assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);

        let mut command = find_browser(FIREFOX_NAMES.iter().copied()).unwrap();
        command.arg("--headless");
        let mut browser = Browser::open(command, &format!("{base}/start"))
            .await
            .unwrap();
        let profile = browser.profile.path().to_owned();
        browser
            .bidi
            .command(
                "browsingContext.navigate",
                json!({
                    "context": browser.completion_context,
                    "url": format!("{}#cancel", browser.completion_url), "wait": "complete"
                }),
            )
            .await
            .unwrap();
        let error = complete_login(browser, &portal, &base, None, std::future::pending())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(!profile.exists());
        assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
        server.abort();
    }
}
