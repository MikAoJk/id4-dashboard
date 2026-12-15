const USERNAME_ENV: &str = "VW_USERNAME";
const PASSWORD_ENV: &str = "VW_PASSWORD";

pub struct Credentials {
    username: String,
    password: String,
}

impl Credentials {
    pub fn from_env() -> std::io::Result<Option<Self>> {
        Self::from_values(std::env::var(USERNAME_ENV), std::env::var(PASSWORD_ENV))
    }

    fn from_values(
        username: Result<String, std::env::VarError>,
        password: Result<String, std::env::VarError>,
    ) -> std::io::Result<Option<Self>> {
        match (username, password) {
            (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => Ok(None),
            (Ok(username), Ok(password)) if !username.trim().is_empty() && !password.is_empty() => {
                Ok(Some(Self { username, password }))
            }
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Set both VW_USERNAME and VW_PASSWORD to nonempty text values, or leave both unset.",
            )),
        }
    }
}

#[cfg(unix)]
pub use unix::{authenticate, run};

#[cfg(unix)]
mod firefox;

#[cfg(not(unix))]
pub async fn run(_: &crate::vw::session::SessionStore) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Browser sign-in currently requires Linux or macOS with Chrome/Chromium or Firefox.",
    ))
}

#[cfg(not(unix))]
pub async fn authenticate(
    sessions: &crate::vw::session::SessionStore,
    _: Option<Credentials>,
    _: impl std::future::Future<Output = std::io::Result<()>>,
) -> std::io::Result<()> {
    run(sessions).await
}

#[cfg(unix)]
mod unix {
    use super::{Credentials, PASSWORD_ENV, USERNAME_ENV, firefox};
    use crate::{
        parse_cookie,
        vw::{
            portal::{BASE, CONNECT_PATH, LOGIN_URL, MYVOLKSWAGEN_PATH, Portal, VEHICLES_PATH},
            session::SessionStore,
        },
    };
    use axum::http::HeaderValue;
    use command_fds::{CommandFdExt, FdMapping};
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::{
        env,
        ffi::OsStr,
        future::Future,
        io,
        os::{fd::OwnedFd, unix::net::UnixStream as StdUnixStream},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::Duration,
    };
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{
            UnixStream,
            unix::{OwnedReadHalf, OwnedWriteHalf},
        },
        process::Child,
        time::{Instant, sleep, timeout},
    };

    pub(super) const MAX_MESSAGE: u64 = 256 * 1024;
    const IDENTITY_ORIGIN: &str = "https://identity.vwgroup.io";
    const CHROMIUM_NAMES: &[&str] = &[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    pub(super) const FIREFOX_NAMES: &[&str] = &[
        "firefox",
        "firefox-esr",
        "/Applications/Firefox.app/Contents/MacOS/firefox",
    ];

    pub(super) trait LoginBrowser: Send {
        fn portal_url(&mut self) -> impl Future<Output = io::Result<String>> + Send;
        fn check_cancelled(&mut self) -> impl Future<Output = io::Result<()>> + Send;
        fn submit_credentials(
            &mut self,
            expression: String,
        ) -> impl Future<Output = io::Result<bool>> + Send;
        fn cookies(
            &mut self,
            urls: Vec<String>,
        ) -> impl Future<Output = io::Result<Option<HeaderValue>>> + Send;
        fn close(self) -> impl Future<Output = io::Result<()>> + Send;
    }

    struct DevTools {
        reader: BufReader<OwnedReadHalf>,
        writer: OwnedWriteHalf,
        next_id: u64,
    }

    struct Browser {
        child: Child,
        devtools: DevTools,
        session_id: String,
        login_session_id: Option<String>,
        completion_target_id: String,
        login_target_id: String,
        completion_url: String,
        profile: TempDir,
    }

    #[derive(Deserialize)]
    struct Cookies {
        cookies: Vec<Cookie>,
    }

    #[derive(Deserialize)]
    struct Cookie {
        name: String,
        value: String,
    }

    pub async fn run(sessions: &SessionStore) -> io::Result<()> {
        println!("Sign in directly with Volkswagen in the separate browser window.");
        println!("Complete any verification or consent in Norwegian myVolkswagen.");
        println!("Sign-in is detected automatically and connects every card.");
        println!("Close the window or press Ctrl+C to cancel. Sign-in times out after 10 minutes.");

        authenticate(sessions, None, tokio::signal::ctrl_c()).await?;
        println!(
            "VW session saved in {}. No password is stored.",
            crate::vw::session::COOKIE_FILE
        );
        println!("Start the dashboard with cargo run, or refresh it if it is already running.");
        Ok(())
    }

    pub async fn authenticate(
        sessions: &SessionStore,
        credentials: Option<Credentials>,
        cancellation: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        let portal = Portal::new().map_err(io::Error::other)?;
        tokio::pin!(cancellation);
        if credentials.is_some() {
            let reuse = tokio::select! {
                reuse = reusable_session(sessions, &portal) => reuse?,
                signal = &mut cancellation => return signal.and_then(|()| Err(cancelled())),
            };
            if reuse {
                return Ok(());
            }
        }
        let mut command = browser_command()?;
        command.env_remove(USERNAME_ENV).env_remove(PASSWORD_ENV);
        let cookie = if is_firefox(command.get_program()) {
            complete_login(
                firefox::Browser::open(command, LOGIN_URL).await?,
                &portal,
                BASE,
                credentials,
                cancellation,
            )
            .await?
        } else {
            complete_login(
                Browser::open(command, LOGIN_URL).await?,
                &portal,
                BASE,
                credentials,
                cancellation,
            )
            .await?
        };
        sessions.save(&cookie).await
    }

    async fn reusable_session(sessions: &SessionStore, portal: &Portal) -> io::Result<bool> {
        match sessions.load().await {
            Ok(Some(cookie)) => match portal.validate_session(&cookie).await {
                Ok(()) => Ok(true),
                Err(error) if error.code == "auth_required" => Ok(false),
                Err(error) => Err(io::Error::other(error.message)),
            },
            Ok(None) => Ok(false),
            Err(error) if error.code == "invalid_session" => Ok(false),
            Err(error) => Err(io::Error::other(error.message)),
        }
    }

    pub(super) async fn complete_login(
        mut browser: impl LoginBrowser,
        portal: &Portal,
        base: &str,
        credentials: Option<Credentials>,
        cancellation: impl Future<Output = io::Result<()>>,
    ) -> io::Result<HeaderValue> {
        let result = tokio::select! {
            result = timeout(Duration::from_secs(600), authenticated_cookie(&mut browser, portal, base, credentials)) => result.unwrap_or_else(|_| Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "VW sign-in timed out. Start sign-in again to try again.",
            ))),
            signal = cancellation => match signal {
                Ok(()) => Err(io::Error::new(io::ErrorKind::Interrupted, "VW sign-in cancelled. Your saved session has not changed.")),
                Err(error) => Err(error),
            },
        };
        let closed = browser.close().await;
        let cookie = match result {
            Ok(cookie) => {
                closed?;
                cookie
            }
            Err(error) => {
                if let Err(cleanup) = closed {
                    eprintln!("Could not clean up the sign-in browser: {cleanup}");
                }
                return Err(error);
            }
        };
        Ok(cookie)
    }

    pub(super) async fn authenticated_cookie(
        browser: &mut impl LoginBrowser,
        portal: &Portal,
        base: &str,
        mut credentials: Option<Credentials>,
    ) -> io::Result<HeaderValue> {
        let mut last_attempt: Option<Instant> = None;
        loop {
            let url = browser.portal_url().await?;
            browser.check_cancelled().await?;
            if is_identity_login(&url)
                && let Some(pending) = credentials.take()
            {
                let args = json!([pending.username, pending.password]);
                let expression = format!("({})(...{args})", include_str!("login/submit.js"));
                match browser.submit_credentials(expression).await {
                    Ok(false) => credentials = Some(pending),
                    Ok(true) => {}
                    Err(_) => {
                        // An interrupted command may already have submitted the form.
                        eprintln!(
                            "Could not confirm automatic VW sign-in. Continue in the sign-in window."
                        );
                    }
                }
            }
            if returned_to_portal(&url, base)
                && last_attempt
                    .is_none_or(|attempted| attempted.elapsed() >= Duration::from_secs(5))
                && let Some(cookie) = browser
                    .cookies(vec![
                        format!("{base}{VEHICLES_PATH}"),
                        format!("{base}{CONNECT_PATH}"),
                    ])
                    .await?
            {
                match portal.validate_session(&cookie).await {
                    Ok(()) => {
                        browser.check_cancelled().await?;
                        return Ok(cookie);
                    }
                    Err(error) if error.code == "auth_required" => {
                        last_attempt = Some(Instant::now());
                    }
                    Err(error) => return Err(io::Error::other(error.message)),
                }
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    fn is_identity_login(url: &str) -> bool {
        reqwest::Url::parse(url).is_ok_and(|url| {
            url.origin().ascii_serialization() == IDENTITY_ORIGIN
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/u/login"
        })
    }

    fn is_firefox(program: &OsStr) -> bool {
        Path::new(program)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("firefox"))
    }

    fn browser_command() -> io::Result<Command> {
        if let Some(browser) = env::var_os("VW_BROWSER") {
            if browser.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "VW_BROWSER must name a Chrome/Chromium or Firefox executable.",
                ));
            }
            return Ok(Command::new(browser));
        }
        find_browser(FIREFOX_NAMES.iter().chain(CHROMIUM_NAMES).copied())
    }

    pub(super) fn find_browser(
        names: impl IntoIterator<Item = &'static str>,
    ) -> io::Result<Command> {
        let paths: Vec<PathBuf> = env::var_os("PATH")
            .map(|path| env::split_paths(&path).collect())
            .unwrap_or_default();
        for name in names {
            for directory in &paths {
                let executable = directory.join(name);
                if executable.is_file() {
                    return Ok(Command::new(executable));
                }
            }
            if Path::new(name).is_absolute() && Path::new(name).is_file() {
                return Ok(Command::new(name));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Install Chrome/Chromium or Firefox, or set VW_BROWSER to its executable path when starting the dashboard.",
        ))
    }

    #[cfg(test)]
    fn chromium_command() -> io::Result<Command> {
        if let Some(browser) = env::var_os("VW_BROWSER")
            && !browser.is_empty()
            && !is_firefox(&browser)
        {
            return Ok(Command::new(browser));
        }
        find_browser(CHROMIUM_NAMES.iter().copied())
    }

    pub(super) fn login_profile(root: Option<&Path>) -> io::Result<(TempDir, String)> {
        use std::os::unix::fs::PermissionsExt;
        let mut builder = tempfile::Builder::new();
        builder.prefix("id4-vw-login-");
        let profile = match root {
            Some(root) => builder.tempdir_in(root)?,
            None => builder.tempdir()?,
        };
        std::fs::set_permissions(profile.path(), std::fs::Permissions::from_mode(0o700))?;
        let completion_page = profile.path().join("login.html");
        std::fs::write(&completion_page, include_str!("../../web/login.html"))?;
        let completion_url = reqwest::Url::from_file_path(&completion_page)
            .map_err(|_| io::Error::other("Could not create the local sign-in page."))?
            .to_string();
        Ok((profile, completion_url))
    }

    pub(super) async fn stop_browser(child: &mut Child) -> io::Result<()> {
        if child.try_wait()?.is_none() {
            match timeout(Duration::from_secs(3), child.wait()).await {
                Ok(result) => {
                    result?;
                }
                Err(_) => {
                    eprintln!("The sign-in browser did not exit; terminating this login instance.");
                    child.kill().await?;
                }
            }
        }
        Ok(())
    }

    impl Browser {
        async fn open(mut command: Command, base: &str) -> io::Result<Self> {
            let (profile, completion_url) = login_profile(None)?;
            let (parent, child) = StdUnixStream::pair()?;
            parent.set_nonblocking(true)?;
            let child: OwnedFd = child.into();
            command
                .arg(format!("--user-data-dir={}", profile.path().display()))
                .args([
                    "--remote-debugging-pipe",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-sync",
                    "--no-startup-window",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .fd_mappings(vec![
                    FdMapping {
                        parent_fd: child.try_clone()?,
                        child_fd: 3,
                    },
                    FdMapping {
                        parent_fd: child,
                        child_fd: 4,
                    },
                ])
                .map_err(io::Error::other)?;
            let child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| io::Error::new(error.kind(), format!("Could not start Chrome/Chromium. Check VW_BROWSER and your desktop session: {error}")))?;
            let (reader, writer) = UnixStream::from_std(parent)?.into_split();
            let mut browser = Self {
                child,
                devtools: DevTools {
                    reader: BufReader::new(reader),
                    writer,
                    next_id: 0,
                },
                session_id: String::new(),
                login_session_id: None,
                completion_target_id: String::new(),
                login_target_id: String::new(),
                completion_url,
                profile,
            };
            let opened = timeout(Duration::from_secs(20), browser.navigate(base))
                .await
                .unwrap_or_else(|_| Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Chrome/Chromium did not open the sign-in page. Check your desktop session and try again.",
                )));
            if let Err(error) = opened {
                if let Err(cleanup) = browser.close().await {
                    eprintln!("Could not clean up the sign-in browser: {cleanup}");
                }
                return Err(error);
            }
            Ok(browser)
        }

        async fn navigate(&mut self, base: &str) -> io::Result<()> {
            let target = self
                .devtools
                .command(
                    "Target.createTarget",
                    json!({"url": self.completion_url}),
                    None,
                )
                .await?;
            self.completion_target_id = target
                .get("targetId")
                .and_then(Value::as_str)
                .ok_or_else(protocol_error)?
                .to_owned();
            let attached = self
                .devtools
                .command(
                    "Target.attachToTarget",
                    json!({"targetId": self.completion_target_id, "flatten": true}),
                    None,
                )
                .await?;
            self.session_id = attached
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(protocol_error)?
                .to_owned();
            let target = self
                .devtools
                .command("Target.createTarget", json!({"url": base}), None)
                .await?;
            self.login_target_id = target
                .get("targetId")
                .and_then(Value::as_str)
                .ok_or_else(protocol_error)?
                .to_owned();
            Ok(())
        }

        #[cfg(test)]
        async fn authenticated_cookie(
            &mut self,
            portal: &Portal,
            base: &str,
        ) -> io::Result<HeaderValue> {
            authenticated_cookie(self, portal, base, None).await
        }

        async fn check_cancelled(&mut self) -> io::Result<()> {
            let history = self
                .devtools
                .command(
                    "Page.getNavigationHistory",
                    json!({}),
                    Some(&self.session_id),
                )
                .await?;
            let current = history
                .get("currentIndex")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(protocol_error)?;
            let url = history
                .get("entries")
                .and_then(Value::as_array)
                .and_then(|entries| entries.get(current))
                .and_then(|entry| entry.get("url"))
                .and_then(Value::as_str)
                .ok_or_else(protocol_error)?;
            if url == format!("{}#cancel", self.completion_url) {
                return Err(cancelled());
            }
            Ok(())
        }

        async fn cookies(&mut self, urls: Vec<String>) -> io::Result<Option<HeaderValue>> {
            let result = self
                .devtools
                .command(
                    "Network.getCookies",
                    json!({"urls": urls}),
                    Some(&self.session_id),
                )
                .await?;
            cookie_header(result)
        }

        async fn close(mut self) -> io::Result<()> {
            if self.child.try_wait()?.is_none() {
                let closing = timeout(
                    Duration::from_secs(3),
                    self.devtools.command("Browser.close", json!({}), None),
                )
                .await;
                if !matches!(closing, Ok(Ok(_))) {
                    eprintln!(
                        "The sign-in browser did not confirm shutdown; waiting for it to exit."
                    );
                }
            }
            stop_browser(&mut self.child).await?;
            self.profile.close()?;
            Ok(())
        }
    }

    impl LoginBrowser for Browser {
        async fn portal_url(&mut self) -> io::Result<String> {
            if self.child.try_wait()?.is_some() {
                return Err(cancelled());
            }
            let targets = self
                .devtools
                .command("Target.getTargets", json!({}), None)
                .await?;
            let targets = targets
                .get("targetInfos")
                .and_then(Value::as_array)
                .ok_or_else(protocol_error)?;
            if !targets
                .iter()
                .any(|target| target["targetId"] == self.completion_target_id)
            {
                return Err(cancelled());
            }
            targets
                .iter()
                .find(|target| target["targetId"] == self.login_target_id)
                .ok_or_else(cancelled)?
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(protocol_error)
        }

        async fn check_cancelled(&mut self) -> io::Result<()> {
            Browser::check_cancelled(self).await
        }

        async fn submit_credentials(&mut self, expression: String) -> io::Result<bool> {
            if self.login_session_id.is_none() {
                let attached = self
                    .devtools
                    .command(
                        "Target.attachToTarget",
                        json!({"targetId": self.login_target_id, "flatten": true}),
                        None,
                    )
                    .await?;
                self.login_session_id = Some(
                    attached["sessionId"]
                        .as_str()
                        .ok_or_else(protocol_error)?
                        .to_owned(),
                );
            }
            let result = self
                .devtools
                .command(
                    "Runtime.evaluate",
                    json!({"expression": expression, "returnByValue": true}),
                    self.login_session_id.as_deref(),
                )
                .await?;
            result["result"]["value"]
                .as_bool()
                .ok_or_else(protocol_error)
        }

        async fn cookies(&mut self, urls: Vec<String>) -> io::Result<Option<HeaderValue>> {
            Browser::cookies(self, urls).await
        }

        async fn close(self) -> io::Result<()> {
            Browser::close(self).await
        }
    }

    impl DevTools {
        async fn command(
            &mut self,
            method: &str,
            params: Value,
            session: Option<&str>,
        ) -> io::Result<Value> {
            self.next_id += 1;
            let mut request = json!({"id": self.next_id, "method": method, "params": params});
            if let Some(session) = session {
                request["sessionId"] = json!(session);
            }
            let mut bytes = serde_json::to_vec(&request).map_err(|_| protocol_error())?;
            bytes.push(0);
            self.writer.write_all(&bytes).await?;
            loop {
                let mut bytes = Vec::new();
                (&mut self.reader)
                    .take(MAX_MESSAGE + 1)
                    .read_until(0, &mut bytes)
                    .await?;
                if bytes.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Chrome/Chromium closed the sign-in connection. Check that the browser can open on your desktop.",
                    ));
                }
                if bytes.len() as u64 > MAX_MESSAGE || bytes.pop() != Some(0) {
                    return Err(protocol_error());
                }
                let response: Value =
                    serde_json::from_slice(&bytes).map_err(|_| protocol_error())?;
                if response.get("id").and_then(Value::as_u64) == Some(self.next_id) {
                    if response.get("error").is_some() {
                        return Err(protocol_error());
                    }
                    return response.get("result").cloned().ok_or_else(protocol_error);
                }
            }
        }
    }

    fn protocol_error() -> io::Error {
        io::Error::other(
            "Chrome/Chromium returned an unexpected sign-in response. Update the browser and try again.",
        )
    }

    fn returned_to_portal(url: &str, base: &str) -> bool {
        let (Ok(url), Ok(base)) = (reqwest::Url::parse(url), reqwest::Url::parse(base)) else {
            return false;
        };
        url.origin() == base.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == MYVOLKSWAGEN_PATH
    }

    pub(super) fn cancelled() -> io::Error {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "VW sign-in cancelled. Your saved session has not changed.",
        )
    }

    pub(super) fn cookie_header(result: Value) -> io::Result<Option<HeaderValue>> {
        let cookies: Cookies = serde_json::from_value(result).map_err(|_| protocol_error())?;
        if cookies.cookies.is_empty() {
            return Ok(None);
        }
        let text = cookies
            .cookies
            .into_iter()
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect::<Vec<_>>()
            .join("; ");
        parse_cookie(&text)
            .map(Some)
            .map_err(|_| io::Error::other("VW returned an invalid session. Start sign-in again."))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use axum::{
            Json, Router,
            extract::Request,
            http::{StatusCode, header},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        #[test]
        fn credential_configuration_is_opt_in_and_requires_both_values() {
            use std::env::VarError::NotPresent;

            assert!(
                Credentials::from_values(Err(NotPresent), Err(NotPresent))
                    .unwrap()
                    .is_none()
            );
            for (username, password) in [
                (Ok("driver@example.test".into()), Err(NotPresent)),
                (Err(NotPresent), Ok("fixture".into())),
                (Ok("  ".into()), Ok("fixture".into())),
                (Ok("driver@example.test".into()), Ok(String::new())),
            ] {
                assert!(Credentials::from_values(username, password).is_err());
            }
            let credentials = Credentials::from_values(
                Ok("driver@example.test".into()),
                Ok(" fixture \\\" ".into()),
            )
            .unwrap()
            .unwrap();
            assert_eq!(credentials.password, " fixture \\\" ");
        }

        #[tokio::test]
        async fn auto_login_submits_once_and_only_on_the_identity_login_page() {
            struct FixtureBrowser {
                pages: std::vec::IntoIter<&'static str>,
                page: String,
                attempts: usize,
            }

            impl LoginBrowser for FixtureBrowser {
                async fn portal_url(&mut self) -> io::Result<String> {
                    self.page = self.pages.next().ok_or_else(cancelled)?.to_owned();
                    Ok(self.page.clone())
                }

                async fn check_cancelled(&mut self) -> io::Result<()> {
                    Ok(())
                }

                async fn submit_credentials(&mut self, expression: String) -> io::Result<bool> {
                    assert!(
                        self.page
                            .starts_with("https://identity.vwgroup.io/u/login?state=")
                    );
                    assert!(
                        expression
                            .ends_with(r#"(...["driver@example.test","synthetic\"password"])"#)
                    );
                    self.attempts += 1;
                    // The first evaluation finds a form that is not ready yet.
                    Ok(self.attempts == 2)
                }

                async fn cookies(&mut self, _: Vec<String>) -> io::Result<Option<HeaderValue>> {
                    unreachable!("the fixture never returns to the dashboard");
                }

                async fn close(self) -> io::Result<()> {
                    Ok(())
                }
            }

            let mut browser = FixtureBrowser {
                pages: vec![
                    "https://identity.vwgroup.io.example.test/u/login",
                    "http://identity.vwgroup.io/u/login",
                    "https://identity.vwgroup.io/u/mfa",
                    "https://identity.vwgroup.io/u/login?state=1",
                    "https://identity.vwgroup.io/u/login?state=2",
                    "https://identity.vwgroup.io/u/login?state=3",
                ]
                .into_iter(),
                page: String::new(),
                attempts: 0,
            };
            let credentials = Credentials {
                username: "driver@example.test".into(),
                password: "synthetic\"password".into(),
            };
            let result = authenticated_cookie(
                &mut browser,
                &Portal::fixture(BASE.into()),
                BASE,
                Some(credentials),
            )
            .await;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(browser.attempts, 2);
        }

        #[tokio::test]
        async fn startup_reuses_valid_session_but_not_missing_or_expired_session() {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let portal = Portal::fixture(format!("http://{}", listener.local_addr().unwrap()));
            let endpoint = Router::new().route(
                VEHICLES_PATH,
                get(|request: Request| async move {
                    if request.headers()[header::COOKIE]
                        .to_str()
                        .unwrap()
                        .contains("session=expired")
                    {
                        StatusCode::UNAUTHORIZED.into_response()
                    } else {
                        Json(json!({"relations": [], "isCompleteResponse": true})).into_response()
                    }
                }),
            );
            let server =
                tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
            let sessions = SessionStore::fixture();
            assert!(!reusable_session(&sessions, &portal).await.unwrap());
            for (session, reusable) in [("current", true), ("expired", false)] {
                let cookie =
                    parse_cookie(&format!("session={session}; csrf_token=fixture")).unwrap();
                sessions.save(&cookie).await.unwrap();
                assert_eq!(
                    reusable_session(&sessions, &portal).await.unwrap(),
                    reusable
                );
                assert_eq!(sessions.load().await.unwrap(), Some(cookie));
            }
            server.abort();
        }

        #[test]
        fn firefox_executables_select_the_native_backend() {
            for program in [
                "firefox",
                "/usr/bin/firefox-esr",
                "/Applications/Firefox.app/Contents/MacOS/firefox",
                "Firefox",
            ] {
                assert!(is_firefox(OsStr::new(program)));
            }
            for program in ["chromium", "google-chrome", "/usr/bin/brave-browser", ""] {
                assert!(!is_firefox(OsStr::new(program)));
            }
        }

        #[test]
        fn browser_cookies_are_validated_and_sensitive() {
            let cookie = cookie_header(json!({"cookies": [
                {"name": "session", "value": "fixture==", "httpOnly": true},
                {"name": "other", "value": ""}
            ]}))
            .unwrap()
            .unwrap();
            assert_eq!(cookie, "session=fixture==; other=");
            assert!(cookie.is_sensitive());
            for value in [
                json!({}),
                json!({"cookies": [{"name": "bad:name", "value": "fixture"}]}),
                json!({"cookies": [{"name": "session", "value": "a\r\nHost: example.com"}]}),
                json!({"cookies": [{"name": "session", "value": "x".repeat(32_769)}]}),
            ] {
                assert!(cookie_header(value).is_err());
            }
            assert!(cookie_header(json!({"cookies": []})).unwrap().is_none());
        }

        #[test]
        fn automatic_login_requires_returning_to_the_exact_norwegian_portal() {
            assert!(returned_to_portal(
                &format!("{BASE}{MYVOLKSWAGEN_PATH}?signed-in=true#vehicle"),
                BASE
            ));
            for url in [
                format!("https://www.volkswagen.de{MYVOLKSWAGEN_PATH}"),
                format!("https://www.volkswagen.no.attacker.invalid{MYVOLKSWAGEN_PATH}"),
                format!("http://www.volkswagen.no{MYVOLKSWAGEN_PATH}"),
                format!("{BASE}:444{MYVOLKSWAGEN_PATH}"),
                format!("https://user@www.volkswagen.no{MYVOLKSWAGEN_PATH}"),
                format!("{BASE}/login?redirectUrl={MYVOLKSWAGEN_PATH}"),
                format!("{BASE}{MYVOLKSWAGEN_PATH}/unrelated"),
                "not-a-url".to_owned(),
            ] {
                assert!(!returned_to_portal(&url, BASE), "{url}");
            }
        }

        async fn protocol_response(payload: Vec<u8>) -> io::Result<Value> {
            let (client, mut server) = UnixStream::pair().unwrap();
            let fixture = tokio::spawn(async move {
                let mut request = Vec::new();
                BufReader::new(&mut server)
                    .read_until(0, &mut request)
                    .await
                    .unwrap();
                request.pop();
                let request: Value = serde_json::from_slice(&request).unwrap();
                assert_eq!(request["id"], 1);
                assert_eq!(request["sessionId"], "fixture-session");
                server.write_all(&payload).await.unwrap();
            });
            let (reader, writer) = client.into_split();
            let mut devtools = DevTools {
                reader: BufReader::new(reader),
                writer,
                next_id: 0,
            };
            let result = devtools
                .command("Fixture.command", json!({}), Some("fixture-session"))
                .await;
            fixture.await.unwrap();
            result
        }

        #[tokio::test]
        async fn browser_protocol_handles_events_and_bounds_and_redacts_errors() {
            let value = protocol_response(
                b"{\"method\":\"Target.attachedToTarget\",\"params\":{}}\0{\"id\":1,\"result\":{\"ok\":true}}\0".to_vec(),
            ).await.unwrap();
            assert_eq!(value["ok"], true);
            for payload in [
                b"{\"id\":1,\"error\":{\"message\":\"private-browser-details\"}}\0".to_vec(),
                b"private-browser-details\0".to_vec(),
                b"{\"id\":1}\0".to_vec(),
                b"{\"id\":1,\"result\":{}}".to_vec(),
                vec![b'x'; MAX_MESSAGE as usize + 1],
                Vec::new(),
            ] {
                let error = protocol_response(payload).await.unwrap_err();
                assert!(!error.to_string().contains("private-browser-details"));
            }
        }

        async fn evaluate(browser: &mut Browser, session: &str, expression: &str) -> Value {
            let result = browser
                .devtools
                .command(
                    "Runtime.evaluate",
                    json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
                    Some(session),
                )
                .await
                .unwrap();
            assert!(result.get("exceptionDetails").is_none(), "{result}");
            result["result"]["value"].clone()
        }

        async fn return_to_portal(browser: &mut Browser, base: &str) {
            let attached = browser
                .devtools
                .command(
                    "Target.attachToTarget",
                    json!({"targetId": browser.login_target_id, "flatten": true}),
                    None,
                )
                .await
                .unwrap();
            browser
                .devtools
                .command(
                    "Page.navigate",
                    json!({"url": format!("{base}{MYVOLKSWAGEN_PATH}")}),
                    attached["sessionId"].as_str(),
                )
                .await
                .unwrap();
        }

        async fn wait_for_page(browser: &mut Browser, session: &str, expression: &str) {
            let result = timeout(Duration::from_secs(10), async {
                loop {
                    if evaluate(browser, session, expression).await == true {
                        break;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            if result.is_err() {
                let state = evaluate(
                    browser,
                    session,
                    r#"({
                    ready: document.readyState,
                    clock: typeof testClock,
                    requests: window.testClock?.requests,
                    loading: typeof loading === "boolean" ? loading : null,
                    status: document.getElementById('status-title')?.textContent,
                })"#,
                )
                .await;
                panic!("Timed out waiting for {expression}. Page state: {state}");
            }
        }

        fn login_fixture_reply(state: usize) -> Value {
            let state = ["idle", "running", "ready", "failed", "cancelled"][state];
            json!({"state": state, "message": if state == "idle" { String::new() } else { format!("fixture-{state}") }})
        }

        #[tokio::test]
        #[ignore = "requires installed Chrome or Chromium"]
        async fn chrome_website_login_button_fetches_data_resumes_and_reports_failures() {
            use axum::{middleware, response::Html};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let base = format!("http://127.0.0.1:{port}");
            let state = Arc::new(AtomicUsize::new(0));
            let dashboard_state = Arc::new(std::sync::Mutex::new("not_configured"));
            let starts = Arc::new(AtomicUsize::new(0));
            let status_reads = Arc::new(AtomicUsize::new(0));
            let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
            let slow_request = Arc::new(AtomicBool::new(false));
            let failed_dashboard = Arc::new(AtomicBool::new(false));
            let slow_started = Arc::new(tokio::sync::Notify::new());
            let release_slow = Arc::new(tokio::sync::Notify::new());
            let app = Arc::new(crate::App {
                portal: Portal::fixture(base.clone()),
                sessions: SessionStore::fixture(),
                port,
                cache: tokio::sync::Mutex::new(crate::Cache::default()),
                login: tokio::sync::Mutex::new(crate::Login::default()),
            });
            let fixture = Router::new()
                .route("/", get(|| async { Html(include_str!("../../web/index.html")) }))
                .route("/app.js", get(|| async {
                    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], include_str!("../../web/assets/app.js"))
                }))
                .route("/styles.css", get(|| async {
                    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], include_str!("../../web/assets/styles.css"))
                }))
                .route("/web/8399.jpg", get(|| async {
                    ([(header::CONTENT_TYPE, "image/jpeg")], include_bytes!("../../web/assets/8399.jpg").as_slice())
                }))
                .route("/api/login", get({
                    let state = state.clone();
                    let reads = status_reads.clone();
                    move || {
                        reads.fetch_add(1, Ordering::SeqCst);
                        let reply = login_fixture_reply(state.load(Ordering::SeqCst));
                        async move { Json(reply) }
                    }
                }).post({
                    let state = state.clone();
                    let starts = starts.clone();
                    let base = base.clone();
                    move |request: Request| {
                        assert_eq!(request.headers()[header::ORIGIN], base);
                        state.store(1, Ordering::SeqCst);
                        starts.fetch_add(1, Ordering::SeqCst);
                        async { (StatusCode::ACCEPTED, Json(login_fixture_reply(1))) }
                    }
                }))
                .route("/api/dashboard", get({
                    let dashboard_state = dashboard_state.clone();
                    let queries = queries.clone();
                    let slow = slow_request.clone();
                    let failed = failed_dashboard.clone();
                    let started = slow_started.clone();
                    let release = release_slow.clone();
                    let checked_at = chrono::Utc::now() - chrono::Duration::minutes(2);
                    move |request: Request| {
                        queries.lock().unwrap().push(request.uri().query().map(str::to_owned));
                        let state = *dashboard_state.lock().unwrap();
                        let connected = state == "ready";
                        let slow = slow.swap(false, Ordering::SeqCst);
                        let failed = failed.load(Ordering::SeqCst);
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            if slow {
                                started.notify_one();
                                release.notified().await;
                            }
                            if failed {
                                return Err(StatusCode::SERVICE_UNAVAILABLE);
                            }
                            Ok(Json(json!({
                                "state": state,
                                "message": "fixture dashboard",
                                "vehicles": if connected { json!([{"vin": "WVWZZZE2ZNE000001", "name": "Fixture ID.4"}]) } else { json!([]) },
                                "selected_vin": if connected { json!("WVWZZZE2ZNE000001") } else { Value::Null },
                                "telemetry": if connected { json!({
                                    "battery": {"value": 72, "recorded_at": chrono::Utc::now()},
                                    "locked": Value::Null
                                }) } else { Value::Null },
                                "report": if connected { json!({
                                    "vin": "WVWZZZE2ZNE000001",
                                    "warnings": {
                                        "carCapturedTimestamp": chrono::Utc::now(),
                                        "mileage_km": 12345,
                                        "warningLights": []
                                    },
                                    "maintenance": {
                                        "carCapturedTimestamp": chrono::Utc::now() - chrono::Duration::minutes(40),
                                        "inspectionDue_days": 180,
                                        "inspectionDue_km": null,
                                        "mileage_km": 12340,
                                        "oilServiceDue_days": null,
                                        "oilServiceDue_km": null
                                    }
                                }) } else { Value::Null },
                                "report_message": Value::Null,
                                "checked_at": checked_at,
                                "next_check_at": Value::Null
                            })))
                        }
                    }
                }))
                .layer(middleware::from_fn_with_state(app, crate::local_only));
            let server = tokio::spawn(async { axum::serve(listener, fixture).await.unwrap() });
            let mut command = chromium_command().unwrap();
            command.arg("--headless=new");
            let mut browser = Browser::open(command, &base).await.unwrap();
            let targets = browser
                .devtools
                .command("Target.getTargets", json!({}), None)
                .await
                .unwrap();
            let target = targets["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .find(|target| target["url"] == format!("{base}/"))
                .unwrap();
            let attached = browser
                .devtools
                .command(
                    "Target.attachToTarget",
                    json!({
                        "targetId": target["targetId"], "flatten": true
                    }),
                    None,
                )
                .await
                .unwrap();
            let session = attached["sessionId"].as_str().unwrap().to_owned();
            wait_for_page(&mut browser, &session,
                "typeof loading === 'boolean' && !loading && document.getElementById('login')?.disabled === false && document.getElementById('login').hidden === false && document.getElementById('refresh') === null && document.getElementById('refresh-status')?.hidden === true && document.getElementById('refresh-status').textContent === '' && document.getElementById('status-message')?.textContent === 'fixture dashboard' && document.getElementById('notice')?.hidden === false && document.getElementById('data-freshness')?.hidden === true && document.getElementById('lock-status') === null"
            ).await;
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "document.getElementById('setup') === null"
                )
                .await,
                true
            );

            slow_request.store(true, Ordering::SeqCst);
            evaluate(&mut browser, &session, "void load()").await;
            timeout(Duration::from_secs(2), slow_started.notified())
                .await
                .unwrap();
            evaluate(&mut browser, &session, "document.getElementById('login').click(); document.getElementById('login').click()").await;
            wait_for_page(&mut browser, &session,
                "document.getElementById('login-status').textContent === 'fixture-running' && document.getElementById('login').disabled && document.getElementById('vehicle').disabled"
            ).await;
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            *dashboard_state.lock().unwrap() = "ready";
            state.store(2, Ordering::SeqCst);
            wait_for_page(&mut browser, &session,
                "document.getElementById('battery-level').value === 72 && !document.getElementById('login').disabled && document.getElementById('login').hidden && document.getElementById('notice').hidden && !document.getElementById('data-freshness').hidden && document.getElementById('data-freshness').textContent === 'Data hentet for 2 minutter siden'"
            ).await;
            release_slow.notify_one();
            sleep(Duration::from_millis(100)).await;
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "document.getElementById('battery-level').value"
                )
                .await,
                72
            );

            *dashboard_state.lock().unwrap() = "auth_required";
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "load().then(() => checkLogin()).then(() => [document.getElementById('login').hidden, document.getElementById('login').disabled, document.getElementById('login-status').textContent])"
                )
                .await,
                json!([false, false, "fixture-ready"])
            );
            evaluate(
                &mut browser,
                &session,
                "document.getElementById('login').click()",
            )
            .await;
            wait_for_page(
                &mut browser,
                &session,
                "document.getElementById('login-status').textContent === 'fixture-running'",
            )
            .await;
            let before_reload = status_reads.load(Ordering::SeqCst);
            browser
                .devtools
                .command("Page.reload", json!({}), Some(&session))
                .await
                .unwrap();
            timeout(Duration::from_secs(5), async {
                while status_reads.load(Ordering::SeqCst) <= before_reload {
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
            wait_for_page(&mut browser, &session,
                "document.getElementById('login-status')?.textContent === 'fixture-running' && document.getElementById('login').disabled && !document.getElementById('login').hidden"
            ).await;
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            *dashboard_state.lock().unwrap() = "ready";
            state.store(2, Ordering::SeqCst);
            wait_for_page(&mut browser, &session,
                "document.getElementById('battery-level').value === 72 && !document.getElementById('login').disabled && document.getElementById('login').hidden"
            ).await;
            assert!(queries.lock().unwrap().last().unwrap().is_none());

            for (fixture_state, message, tone) in [
                (3, "fixture-failed", "error"),
                (4, "fixture-cancelled", "neutral"),
            ] {
                *dashboard_state.lock().unwrap() = "auth_required";
                assert_eq!(
                    evaluate(
                        &mut browser,
                        &session,
                        "load().then(() => !document.getElementById('login').hidden)"
                    )
                    .await,
                    true
                );
                evaluate(
                    &mut browser,
                    &session,
                    "document.getElementById('login').click()",
                )
                .await;
                wait_for_page(
                    &mut browser,
                    &session,
                    "document.getElementById('login-status').textContent === 'fixture-running'",
                )
                .await;
                let before_failure = queries.lock().unwrap().len();
                state.store(fixture_state, Ordering::SeqCst);
                wait_for_page(&mut browser, &session, &format!(
                    "document.getElementById('login-status').textContent === '{message}' && document.getElementById('login-status').dataset.tone === '{tone}' && !document.getElementById('login').disabled && !document.getElementById('login').hidden"
                )).await;
                assert_eq!(queries.lock().unwrap().len(), before_failure);
                assert_eq!(
                    evaluate(
                        &mut browser,
                        &session,
                        "document.getElementById('battery-bar').hidden"
                    )
                    .await,
                    true
                );
            }
            assert_eq!(starts.load(Ordering::SeqCst), 4);
            for (fixture_state, required) in [
                ("not_configured", true),
                ("invalid_session", true),
                ("auth_required", true),
                ("partial_data", false),
                ("rate_limited", false),
                ("timeout", false),
                ("unsafe_session_file", false),
                ("session_file_error", false),
                ("ready", false),
            ] {
                *dashboard_state.lock().unwrap() = fixture_state;
                assert_eq!(
                    evaluate(
                        &mut browser,
                        &session,
                        "load().then(() => [document.getElementById('login').hidden, getComputedStyle(document.getElementById('login')).display !== 'none'])"
                    )
                    .await,
                    json!([!required, required]),
                    "{fixture_state}"
                );
            }
            wait_for_page(&mut browser, &session,
                "document.getElementById('health-report').dataset.state === 'ready' && !document.getElementById('health-report-content').hidden && document.getElementById('health-summary').dataset.state === 'good' && document.getElementById('health-summary').textContent === 'Alt ser bra ut' && !loading"
            ).await;
            assert_eq!(
                evaluate(&mut browser, &session, r#"[
                    document.getElementById('health-report-title').textContent,
                    document.getElementById('health-reading-time').dataset.stale,
                    document.getElementById('health-reading-time').textContent.includes("(eldre data)"),
                    document.getElementById('health-reading-time').title.includes("Rapport hentet for 2 minutter siden."),
                    document.getElementById('health-status').hidden,
                    document.getElementById('health-login') === null,
                    document.getElementById('health-refresh') === null,
                    document.getElementById('health-report').querySelector('pre, details, ul') === null,
                ]"#).await,
                json!(["Kj\u{00f8}ret\u{00f8}y Helserapport", "true", true, true, true, true, true, true])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const body = await fetch('/api/dashboard?vin=WVWZZZE2ZNE000001').then(response => response.json());
                        body.report.warnings.warningLights = [
                            {text: " Fyll p\u00e5 spylerv\u00e6ske. "},
                            {text: "<img src=x onerror=alert(1)>"},
                            {text: " "},
                        ];
                        body.report.warnings.carCapturedTimestamp = null;
                        body.report.maintenance.carCapturedTimestamp = "invalid";
                        body.report.maintenance.inspectionDue_days = -5;
                        body.report.maintenance.inspectionDue_km = 0;
                        body.report.maintenance.oilServiceDue_days = 0;
                        renderHealthReport(body.report, body.checked_at);
                        const result = [
                            document.getElementById('health-summary').dataset.state,
                            document.getElementById('health-summary').textContent,
                            document.getElementById('health-report').querySelector('img, pre, details, ul') === null,
                            document.getElementById('health-report').textContent.includes("<img src=x"),
                            document.getElementById('health-reading-time').textContent,
                            document.getElementById('health-status').hidden,
                            [null, "180", 65535, -2147483648, NaN, Infinity].map(value =>
                                serviceCondition({inspectionDue_days: value}, "inspectionDue")
                            ),
                        ];
                        renderHealthReport(null);
                        result.push(document.getElementById('health-summary').textContent);
                        result.push(document.getElementById('health-summary').dataset.state);
                        result.push(document.getElementById('health-report-content').hidden);
                        result.push(document.getElementById('health-reading-time').textContent);
                        await load();
                        return result;
                    })()"#
                ).await,
                json!([
                    "attention",
                    "Fyll p\u{00e5} spylerv\u{00e6}ske. <img src=x onerror=alert(1)>. \u{00c9}n varsellampe rapportert \u{2013} sjekk instrumentpanelet. Inspeksjon er p\u{00e5} overtid. Oljeservice er forfalt.",
                    true, true,
                    "M\u{00e5}letidspunkt mangler", true,
                    ["unavailable", "unknown", "unknown", "unknown", "unknown", "unknown"],
                    "Ukjent", "unknown", true, ""
                ])
            );
            assert_eq!(
                evaluate(&mut browser, &session, r#"(() => {
                    const report = (maintenance, lights = []) => ({
                        warnings: {warningLights: lights},
                        maintenance,
                    });
                    const cases = [
                        ["positive days", report({inspectionDue_days: 180}), "good"],
                        ["positive distance", report({inspectionDue_km: 10000}), "good"],
                        ["no oil service", report({inspectionDue_days: 180, oilServiceDue_days: null, oilServiceDue_km: null}), "good"],
                        ["positive oil service", report({inspectionDue_days: 180, oilServiceDue_days: 30}), "good"],
                        ["warning light", report({inspectionDue_days: 180}, [{message: "warning"}]), "attention"],
                        ["unknown warning schema", report({inspectionDue_days: 180}, ["warning"]), "attention"],
                        ["overdue inspection days", report({inspectionDue_days: -1}), "attention"],
                        ["inspection due today", report({inspectionDue_days: 0}), "attention"],
                        ["overdue inspection distance", report({inspectionDue_days: 180, inspectionDue_km: -1}), "attention"],
                        ["inspection due distance", report({inspectionDue_km: 0}), "attention"],
                        ["overdue oil service days", report({inspectionDue_days: 180, oilServiceDue_days: -1}), "attention"],
                        ["overdue oil service distance", report({inspectionDue_days: 180, oilServiceDue_km: -1}), "attention"],
                        ["oil service due now", report({inspectionDue_days: 180, oilServiceDue_days: 0}), "attention"],
                        ["missing inspection", report({}), "unknown"],
                        ["null inspection", report({inspectionDue_days: null, inspectionDue_km: null}), "unknown"],
                        ["unsupported inspection", report({inspectionDue_days: "180"}), "unknown"],
                        ["unknown inspection distance", report({inspectionDue_days: 180, inspectionDue_km: "unknown"}), "unknown"],
                        ["unsupported optional service", report({inspectionDue_days: 180, oilServiceDue_days: "unknown"}), "unknown"],
                        ["sentinel distance", report({inspectionDue_days: 180, inspectionDue_km: 65535}), "unknown"],
                        ["known issue with incomplete data", report({inspectionDue_days: "unknown", inspectionDue_km: -1}), "attention"],
                        ["warning without service data", report({}, ["warning"]), "attention"],
                        ["missing warning list", report({inspectionDue_days: 180}, null), "unknown"],
                        ["missing report", null, "unknown"],
                        ["invalid maintenance", report([]), "unknown"],
                        ["maximum days", report({inspectionDue_days: 36500}), "good"],
                        ["days above maximum", report({inspectionDue_days: 36501}), "unknown"],
                        ["negative days at limit", report({inspectionDue_days: -36500}), "attention"],
                        ["negative days past limit", report({inspectionDue_days: -36501}), "unknown"],
                        ["maximum distance", report({inspectionDue_km: 2000000}), "good"],
                        ["distance above maximum", report({inspectionDue_km: 2000001}), "unknown"],
                        ["negative distance at limit", report({inspectionDue_km: -2000000}), "attention"],
                        ["negative distance past limit", report({inspectionDue_km: -2000001}), "unknown"],
                        ...[true, false, NaN, Infinity, -Infinity, 0.5].map(value =>
                            ["invalid interval", report({inspectionDue_days: value}), "unknown"]
                        ),
                    ];
                    return cases.map(([name, value, expected]) => [name, healthSummary(value).state, expected])
                        .filter(([, actual, expected]) => actual !== expected);
                })()"#).await,
                json!([])
            );
            assert_eq!(
                evaluate(&mut browser, &session, r#"[
                    healthSummary({warnings: {warningLights: ["one", "two"]}, maintenance: {}}).text,
                    healthSummary({warnings: {warningLights: []}, maintenance: {inspectionDue_km: 0}}).text,
                    healthSummary({warnings: {warningLights: []}, maintenance: {oilServiceDue_days: 0, oilServiceDue_km: -1}}).text,
                ]"#).await,
                json!([
                    "2 varsellamper rapportert \u{2013} sjekk instrumentpanelet.",
                    "Inspeksjon er forfalt.",
                    "Oljeservice er p\u{00e5} overtid.",
                ])
            );
            assert_eq!(
                evaluate(&mut browser, &session, r#"(async () => {
                    const body = await fetch('/api/dashboard?vin=WVWZZZE2ZNE000001').then(response => response.json());
                    const results = [];
                    const now = new Date().toISOString();
                    const older = new Date(Date.now() - 40 * 60 * 1000).toISOString();
                    const recent = new Date(Date.now() - 2 * 60 * 1000).toISOString();
                    const future = new Date(Date.now() + 10 * 60 * 1000).toISOString();
                    for (const [warnings, maintenance] of [
                        [now, recent], [now, older], [future, older], [null, older], [now, "invalid"],
                    ]) {
                        body.report.warnings.carCapturedTimestamp = warnings;
                        body.report.maintenance.carCapturedTimestamp = maintenance;
                        renderHealthReport(body.report, body.checked_at);
                        const time = document.getElementById('health-reading-time');
                        results.push([
                            time.dataset.stale,
                            time.textContent.startsWith("M\u00e5lt "),
                            time.textContent.includes("(eldre data)"),
                            time.textContent === "Tidspunkt ligger frem i tid",
                            time.textContent === "M\u00e5letidspunkt mangler",
                        ]);
                    }
                    await load();
                    return results;
                })()"#).await,
                json!([
                    ["false", true, false, false, false],
                    ["true", true, true, false, false],
                    ["true", false, false, true, false],
                    ["false", false, false, false, true],
                    ["false", false, false, false, true]
                ])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const originalFetch = window.fetch;
                        const vin = "WVWZZZE2ZNE000001";
                        const valid = await originalFetch(`/api/dashboard?vin=${vin}`).then(response => response.json());
                        const results = [];
                        try {
                            for (const body of [
                                {...valid, report: {...valid.report, vin: "WVWZZZE2ZNE000002"}},
                                {...valid, selected_vin: "WVWZZZE2ZNE000002", report: {...valid.report, vin: "WVWZZZE2ZNE000002"}},
                                {...valid, report: {...valid.report, warnings: {warningLights: null}}},
                                {...valid, report: null},
                                {...valid, report: {...valid.report, maintenance: {}}},
                                {...valid, state: "partial_data", message: "fixture unavailable", report: null, report_message: "fixture unavailable"},
                            ]) {
                                window.fetch = () => Promise.resolve(new Response(JSON.stringify(body)));
                                await load();
                                results.push([
                                    document.getElementById('health-report').dataset.state,
                                    document.getElementById('health-report-content').hidden,
                                    loading,
                                    document.getElementById('health-summary').dataset.state,
                                ]);
                            }
                            window.fetch = () => Promise.resolve(new Response(JSON.stringify({
                                ...valid,
                                state: "rate_limited",
                                message: "fixture retry",
                                vehicles: [],
                                selected_vin: null,
                                telemetry: null,
                                report: null,
                                report_message: null,
                                next_check_at: new Date(Date.now() + 60 * 60 * 1000).toISOString(),
                            }), {status: 429}));
                            await load();
                            results.push([
                                document.getElementById('health-report').dataset.state,
                                document.getElementById('health-report-content').hidden,
                                loading,
                                document.getElementById('health-summary').dataset.state,
                                !document.getElementById('notice').hidden &&
                                    document.getElementById('notice').dataset.tone === "error" &&
                                    document.getElementById('status-message').textContent.startsWith("fixture retry Neste sjekk: "),
                            ]);
                            window.fetch = () => Promise.reject(new TypeError("fixture failure"));
                            await load();
                            results.push([
                                document.getElementById('health-report').dataset.state,
                                document.getElementById('health-report-content').hidden,
                                document.getElementById('battery-bar').hidden,
                                document.getElementById('health-summary').dataset.state,
                            ]);
                        } finally {
                            window.fetch = originalFetch;
                            await load();
                        }
                        return results;
                    })()"#
                ).await,
                json!([
                    ["error", true, false, "unknown"], ["error", true, false, "unknown"], ["error", true, false, "unknown"],
                    ["ready", true, false, "unknown"],
                    ["ready", false, false, "unknown"], ["partial_data", true, false, "unknown"],
                    ["rate_limited", true, false, "unknown", true],
                    ["error", true, true, "unknown"]
                ])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const originalFetch = window.fetch;
                        const firstVin = "WVWZZZE2ZNE000001";
                        const secondVin = "WVWZZZE2ZNE000002";
                        const body = await originalFetch(`/api/dashboard?vin=${firstVin}`).then(response => response.json());
                        const pending = [];
                        try {
                            window.fetch = () => new Promise(resolve => pending.push(resolve));
                            selectedVin = firstVin;
                            const first = load();
                            stopDashboardRequest();
                            selectedVin = secondVin;
                            const second = load();
                            pending[1](new Response(JSON.stringify({
                                ...body,
                                vehicles: [{vin: secondVin, name: "Second fixture"}],
                                selected_vin: secondVin,
                                report: {...body.report, vin: secondVin},
                            })));
                            await second;
                            pending[0](new Response(JSON.stringify({
                                ...body,
                                report: {...body.report, warnings: {warningLights: ["stale warning"]}},
                            })));
                            await first;
                            return [
                                selectedVin,
                                document.getElementById('health-summary').dataset.state,
                                document.getElementById('health-summary').textContent,
                                document.getElementById('health-report-content').hidden,
                            ];
                        } finally {
                            window.fetch = originalFetch;
                            selectedVin = firstVin;
                            await load();
                        }
                    })()"#
                ).await,
                json!(["WVWZZZE2ZNE000002", "good", "Alt ser bra ut", false])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(() => {
                        const cards = [...document.querySelectorAll('[data-charging-only]')];
                        const visibleCount = () => cards.filter(card => getComputedStyle(card).display !== 'none').length;
                        const initiallyHidden = cards.length === 3 && cards.every(card => card.hidden) && visibleCount() === 0;
                        const data = {
                            battery: {value: 72},
                            range_km: {value: 310},
                            odometer_km: {value: 12345},
                            charge_power_kw: {value: 7.2},
                            remaining_seconds: {value: 1800},
                        };
                        const counts = [];
                        for (const state of [
                            null,
                            "UNKNOWN",
                            "CHARGE_STATE_NOT_READY_FOR_CHARGING",
                            "CHARGE_STATE_READY_FOR_CHARGING",
                            "CHARGE_STATE_CHARGING_HV_BATTERY",
                            "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_NOT_CONSERVATION_CHARGING",
                            "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_CONSERVATION",
                            "CHARGE_STATE_DISCHARGING",
                            "CHARGE_STATE_CONSERVATION_CHARGING",
                            "CHARGE_STATE_NOT_READY_FOR_CHARGING",
                            "CHARGE_STATE_CHARGING_HV_BATTERY",
                        ]) {
                            data.charging_state = state === null ? null : {value: state};
                            renderTelemetry(data);
                            counts.push(visibleCount());
                        }
                        renderTelemetry(null);
                        return [
                            initiallyHidden,
                            counts,
                            visibleCount(),
                            ["battery-level", "range-value", "odometer-value"].every(id =>
                                getComputedStyle(document.getElementById(id).closest('.metric')).display !== 'none'
                            ),
                        ];
                    })()"#
                )
                .await,
                json!([true, [0, 0, 0, 0, 3, 0, 0, 0, 3, 0, 3], 0, true])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(() => {
                        const meter = document.querySelector('.battery-card meter');
                        const percent = document.getElementById('battery-percent');
                        const levels = [0, 72.5, 100, null].map(value => {
                            renderTelemetry({battery: value === null ? null : {value}});
                            return [
                                meter.getBoundingClientRect().height > 0,
                                meter.value,
                                percent.getBoundingClientRect().height > 0 &&
                                    getComputedStyle(percent).visibility === 'visible',
                                percent.textContent,
                            ];
                        });
                        return [
                            meter.min,
                            meter.max,
                            levels,
                            !meter.hasAttribute('title'),
                            !meter.hasAttribute('value'),
                            document.querySelector('[data-time-for="battery"]').textContent,
                        ];
                    })()"#
                )
                .await,
                json!([
                    0,
                    100,
                    [
                        [true, 0, true, "0 %"],
                        [true, 72.5, true, "72,5 %"],
                        [true, 100, true, "100 %"],
                        [false, 0, false, ""]
                    ],
                    true,
                    true,
                    "Ingen m\u{00e5}ling"
                ])
            );
            for width in [320, 760, 761, 1280] {
                browser
                    .devtools
                    .command(
                        "Emulation.setDeviceMetricsOverride",
                        json!({"width": width, "height": 900, "deviceScaleFactor": 1, "mobile": false}),
                        Some(&session),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    evaluate(
                        &mut browser,
                        &session,
                        r#"(() => {
                            renderTelemetry({battery: {value: 72}});
                            const dashboard = document.querySelector('.dashboard');
                            const card = document.getElementById('odometer-value').closest('.metric');
                            const heading = card.querySelector('.eyebrow');
                            const style = getComputedStyle(dashboard);
                            const columns = style.gridTemplateColumns.split(' ').map(value => parseFloat(value));
                            const expectedWidth = columns[0] + columns[1] + parseFloat(style.columnGap);
                            const car = document.querySelector('.car-card').getBoundingClientRect();
                            const image = document.querySelector('.car');
                            const imageStyle = getComputedStyle(image);
                            const imageBounds = image.getBoundingClientRect();
                            const health = document.getElementById('health-report');
                            const healthHeading = document.getElementById('health-report-title');
                            const meter = document.getElementById('battery-level');
                            const body = meter.closest('.battery-body');
                            const terminal = document.querySelector('.battery-terminal');
                            const bodyBounds = body.getBoundingClientRect();
                            const terminalBounds = terminal.getBoundingClientRect();
                            const batteryHeading = meter.closest('.battery-card').querySelector('.eyebrow').getBoundingClientRect();
                            const meterBounds = meter.getBoundingClientRect();
                            const percentBounds = document.getElementById('battery-percent').getBoundingClientRect();
                            return [
                                Math.abs(card.getBoundingClientRect().width - expectedWidth) < 1,
                                heading.textContent === 'KILOMETERSTAND',
                                heading.scrollWidth <= heading.clientWidth,
                                document.documentElement.scrollWidth <= document.documentElement.clientWidth,
                                image.complete && image.naturalWidth === 821 && image.naturalHeight === 450,
                                imageStyle.mixBlendMode === 'multiply' && imageStyle.filter === 'brightness(1.25)',
                                getComputedStyle(image.closest('.car-card')).isolation === 'isolate',
                                imageBounds.left >= car.left && imageBounds.right <= car.right,
                                Math.abs(health.getBoundingClientRect().width - expectedWidth) < 1,
                                healthHeading.textContent === 'Kj\u00f8ret\u00f8y Helserapport' && healthHeading.scrollWidth <= healthHeading.clientWidth,
                                meterBounds.height >= 20 &&
                                    meterBounds.left > bodyBounds.left && meterBounds.right < bodyBounds.right &&
                                    parseFloat(getComputedStyle(body).borderRightWidth) >= 2,
                                terminalBounds.width > 0 && terminalBounds.height > 0 &&
                                    terminalBounds.height < bodyBounds.height &&
                                    Math.abs(terminalBounds.left - bodyBounds.right) < 1 &&
                                    Math.abs(terminalBounds.top + terminalBounds.bottom - bodyBounds.top - bodyBounds.bottom) < 2 &&
                                    getComputedStyle(terminal).backgroundColor === getComputedStyle(body).borderRightColor &&
                                    bodyBounds.left >= batteryHeading.left && terminalBounds.right <= batteryHeading.right,
                                percentBounds.width > 0 && percentBounds.height > 0 &&
                                    percentBounds.bottom <= bodyBounds.top &&
                                    bodyBounds.top - percentBounds.bottom <= 8 &&
                                    Math.abs(percentBounds.left + percentBounds.right - bodyBounds.left - bodyBounds.right) < 2,
                            ];
                        })()"#
                    )
                    .await,
                    json!([true, true, true, true, true, true, true, true, true, true, true, true, true]),
                    "Dashboard card layout at {width}px"
                );
            }
            browser
                .devtools
                .command(
                    "Emulation.clearDeviceMetricsOverride",
                    json!({}),
                    Some(&session),
                )
                .await
                .unwrap();
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const body = await fetch('/api/dashboard').then(response => response.json());
                        body.checked_at = new Date(Date.now() - 2 * 60_000).toISOString();
                        const states = [];
                        for (const [recordedAt, label] of [
                            [new Date(Date.now() - 31 * 60 * 1000).toISOString(), "Eldre m\u00e5ling"],
                            [null, ""],
                            ["invalid", ""],
                            [new Date().toISOString(), "M\u00e5lt"],
                            [new Date(Date.now() + 6 * 60 * 1000).toISOString(), "Tidspunkt ligger frem i tid"],
                        ]) {
                            body.telemetry.battery.recorded_at = recordedAt;
                            render(body, true);
                            const notice = document.getElementById('notice');
                            const readingTime = document.querySelector('[data-time-for="battery"]');
                            const freshness = document.getElementById('data-freshness');
                            states.push([
                                notice.hidden,
                                notice.dataset.tone,
                                readingTime.dataset.stale,
                                readingTime.hidden,
                                label ? readingTime.textContent.startsWith(label) : readingTime.textContent === "",
                                freshness.hidden,
                                freshness.textContent,
                            ]);
                        }
                        return states;
                    })()"#
                )
                .await,
                json!([
                    [true, "success", "true", false, true, false, "Data hentet for 2 minutter siden"],
                    [true, "success", "false", true, true, false, "Data hentet for 2 minutter siden"],
                    [true, "success", "false", true, true, false, "Data hentet for 2 minutter siden"],
                    [true, "success", "false", false, true, false, "Data hentet for 2 minutter siden"],
                    [true, "success", "true", false, true, false, "Data hentet for 2 minutter siden"]
                ])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(() => {
                        const originalNow = Date.now;
                        const now = originalNow();
                        const data = {battery: {value: 72}};
                        const freshness = document.getElementById('data-freshness');
                        try {
                            Date.now = () => now;
                            const ages = [-2, 0, 1, 2, 59, 60, 120, 1440, 2880].map(minutes => {
                                renderTelemetry(data, new Date(now - minutes * 60_000).toISOString());
                                return [freshness.hidden, freshness.textContent];
                            });
                            const cachedAt = new Date(now - 2 * 60_000).toISOString();
                            Date.now = () => now + 60_000;
                            renderTelemetry(data, cachedAt);
                            const cached = freshness.textContent;
                            const unavailable = [undefined, null, "invalid"].map(time => {
                                renderTelemetry(data, time);
                                return [freshness.hidden, freshness.textContent];
                            });
                            renderTelemetry(null, cachedAt);
                            unavailable.push([freshness.hidden, freshness.textContent]);
                            return [ages, cached, unavailable];
                        } finally {
                            Date.now = originalNow;
                        }
                    })()"#
                )
                .await,
                json!([
                    [
                        [false, "Data hentet nettopp"],
                        [false, "Data hentet nettopp"],
                        [false, "Data hentet for 1 minutt siden"],
                        [false, "Data hentet for 2 minutter siden"],
                        [false, "Data hentet for 59 minutter siden"],
                        [false, "Data hentet for 1 time siden"],
                        [false, "Data hentet for 2 timer siden"],
                        [false, "Data hentet for 1 d\u{00f8}gn siden"],
                        [false, "Data hentet for 2 d\u{00f8}gn siden"]
                    ],
                    "Data hentet for 3 minutter siden",
                    [[true, ""], [true, ""], [true, ""], [true, ""]]
                ])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const name = document.getElementById('vehicle-name');
                        const parent = name.parentNode;
                        const next = name.nextSibling;
                        name.remove();
                        try {
                            await load();
                            return [
                                document.getElementById('status-title').textContent,
                                loading,
                                document.getElementById('vehicle').disabled,
                                document.getElementById('notice').hidden,
                            ];
                        } finally {
                            parent.insertBefore(name, next);
                        }
                    })()"#
                )
                .await,
                json!(["Kunne ikke vise bildata", false, false, false])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "load().then(() => document.getElementById('notice').hidden)"
                )
                .await,
                true
            );
            failed_dashboard.store(true, Ordering::SeqCst);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "load().then(() => [document.getElementById('status-title').textContent, loading, document.getElementById('notice').hidden, document.getElementById('data-freshness').hidden])"
                )
                .await,
                json!(["Ingen kontakt med den lokale backenden", false, false, true])
            );
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const originalFetch = window.fetch;
                        window.fetch = (...args) => args[0].startsWith('/api/dashboard')
                            ? Promise.reject(new TypeError('fixture network failure'))
                            : originalFetch(...args);
                        try {
                            await load();
                            return [
                                document.getElementById('status-title').textContent,
                                loading,
                                document.getElementById('vehicle').disabled,
                                document.getElementById('notice').hidden,
                                document.getElementById('battery-bar').hidden,
                                document.getElementById('data-freshness').hidden,
                            ];
                        } finally {
                            window.fetch = originalFetch;
                        }
                    })()"#
                )
                .await,
                json!([
                    "Ingen kontakt med den lokale backenden",
                    false,
                    false,
                    false,
                    true,
                    true
                ])
            );
            failed_dashboard.store(false, Ordering::SeqCst);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "load().then(() => [document.getElementById('notice').hidden, document.getElementById('battery-level').value, document.getElementById('data-freshness').hidden, document.getElementById('data-freshness').textContent])"
                )
                .await,
                json!([true, 72, false, "Data hentet for 2 minutter siden"])
            );
            state.store(0, Ordering::SeqCst);
            browser
                .devtools
                .command("Page.enable", json!({}), Some(&session))
                .await
                .unwrap();
            browser
                .devtools
                .command(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"source": r#"(() => {
                        let now = Date.now();
                        let sequence = 0;
                        let hidden = false;
                        let requests = 0;
                        const timers = new Map();
                        const originalFetch = window.fetch.bind(window);
                        const schedule = (callback, delay, interval) => {
                            const id = ++sequence;
                            timers.set(id, {callback, at: now + delay, interval});
                            return id;
                        };
                        Date.now = () => now;
                        window.setTimeout = (callback, delay) => schedule(callback, delay, 0);
                        window.setInterval = (callback, delay) => schedule(callback, delay, delay);
                        window.clearTimeout = window.clearInterval = id => timers.delete(id);
                        Object.defineProperty(document, 'hidden', {get: () => hidden});
                        window.fetch = (...args) => {
                            if (args[0].startsWith('/api/dashboard')) requests++;
                            return originalFetch(...args);
                        };
                        window.testClock = {
                            get requests() { return requests; },
                            get timerCount() { return timers.size; },
                            setHidden(value) {
                                hidden = value;
                                document.dispatchEvent(new Event('visibilitychange'));
                            },
                            async advance(milliseconds) {
                                const target = now + milliseconds;
                                let iterations = 0;
                                while (true) {
                                    const next = [...timers]
                                        .filter(([, timer]) => timer.at <= target)
                                        .sort((a, b) => a[1].at - b[1].at)[0];
                                    if (!next) break;
                                    if (++iterations > 1000) throw new Error('Timer loop did not settle');
                                    const [id, timer] = next;
                                    now = timer.at;
                                    if (timer.interval) timer.at += timer.interval;
                                    else timers.delete(id);
                                    await timer.callback();
                                }
                                now = target;
                            },
                        };
                    })();"#}),
                    Some(&session),
                )
                .await
                .unwrap();
            browser
                .devtools
                .command("Page.reload", json!({}), Some(&session))
                .await
                .unwrap();
            wait_for_page(
                &mut browser,
                &session,
                "typeof testClock !== 'undefined' && testClock.requests === 1 && !loading && document.getElementById('battery-level').value === 72 && document.getElementById('login').hidden && document.getElementById('login-status').textContent === ''",
            )
            .await;
            let before_automatic = queries.lock().unwrap().len();
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    r#"(async () => {
                        const initialAge = document.getElementById('data-freshness').textContent;
                        await testClock.advance(599999);
                        return [
                            testClock.requests,
                            document.getElementById('data-freshness').textContent !== initialAge,
                            document.getElementById('refresh') === null,
                        ];
                    })()"#
                )
                .await,
                json!([1, true, true])
            );
            assert_eq!(queries.lock().unwrap().len(), before_automatic);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "(async () => { await testClock.advance(1); return [testClock.requests, testClock.timerCount, loading]; })()"
                )
                .await,
                json!([2, 2, false])
            );
            assert_eq!(queries.lock().unwrap().len(), before_automatic + 1);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "(async () => { await testClock.advance(600000); return [testClock.requests, testClock.timerCount]; })()"
                )
                .await,
                json!([3, 2])
            );
            assert_eq!(queries.lock().unwrap().len(), before_automatic + 2);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "(async () => { testClock.setHidden(true); await testClock.advance(600000); return testClock.requests; })()"
                )
                .await,
                3
            );
            evaluate(&mut browser, &session, "testClock.setHidden(false)").await;
            wait_for_page(
                &mut browser,
                &session,
                "testClock.requests === 4 && !loading",
            )
            .await;
            assert_eq!(queries.lock().unwrap().len(), before_automatic + 3);
            failed_dashboard.store(true, Ordering::SeqCst);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "(async () => { await testClock.advance(600000); return [testClock.requests, loading, document.getElementById('notice').hidden]; })()"
                )
                .await,
                json!([5, false, false])
            );
            failed_dashboard.store(false, Ordering::SeqCst);
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "(async () => { await testClock.advance(600000); return [testClock.requests, testClock.timerCount, document.getElementById('notice').hidden, document.getElementById('battery-level').value]; })()"
                )
                .await,
                json!([6, 2, true, 72])
            );
            assert_eq!(queries.lock().unwrap().len(), before_automatic + 5);
            browser.close().await.unwrap();
            server.abort();
        }

        #[tokio::test]
        #[ignore = "requires installed Chrome or Chromium"]
        async fn chrome_login_detects_completion_validates_and_cancels_without_a_port() {
            let attempts = Arc::new(AtomicUsize::new(0));
            let observed = attempts.clone();
            let authorized = Arc::new(AtomicBool::new(false));
            let allowed = authorized.clone();
            let fixture = Router::new()
                .route(
                    "/",
                    get(|| async {
                        let mut response = "VW fixture".into_response();
                        for cookie in [
                            "session=fixture; Path=/app/authproxy; HttpOnly; SameSite=Lax",
                            "csrf_token=fixture-token; Path=/; SameSite=Lax",
                        ] {
                            response
                                .headers_mut()
                                .append(header::SET_COOKIE, HeaderValue::from_static(cookie));
                        }
                        response
                    }),
                )
                .route(MYVOLKSWAGEN_PATH, get(|| async { "myVolkswagen fixture" }))
                .route(
                    VEHICLES_PATH,
                    get(move |request: Request| {
                        observed.fetch_add(1, Ordering::SeqCst);
                        let authorized = allowed.load(Ordering::SeqCst);
                        async move {
                            let cookie = request.headers()[header::COOKIE].to_str().unwrap();
                            assert!(cookie.contains("session=fixture"));
                            assert!(cookie.contains("csrf_token=fixture-token"));
                            assert!(!cookie.contains("not-for-the-api"));
                            assert_eq!(request.headers()["x-csrf-token"], "fixture-token");
                            assert!(!request.headers().contains_key(header::AUTHORIZATION));
                            if !authorized {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            Json(json!({"relations": []})).into_response()
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async { axum::serve(listener, fixture).await.unwrap() });
            let mut command = chromium_command().unwrap();
            command.arg("--headless=new");
            let mut browser = Browser::open(command, &base).await.unwrap();
            let profile = browser.profile.path().to_owned();
            assert!(!profile.join("DevToolsActivePort").exists());
            timeout(Duration::from_secs(10), async {
                loop {
                    let result = browser
                        .devtools
                        .command(
                            "Network.getCookies",
                            json!({
                                "urls": [format!("{base}{VEHICLES_PATH}")]
                            }),
                            Some(&browser.session_id),
                        )
                        .await
                        .unwrap();
                    if result["cookies"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|cookie| cookie["name"] == "session" && cookie["httpOnly"] == true)
                    {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            for (url, name, path) in [
                ("https://unrelated.invalid/".to_owned(), "unrelated", "/"),
                (format!("{base}/private/"), "private", "/private/"),
            ] {
                browser
                    .devtools
                    .command(
                        "Network.setCookie",
                        json!({
                            "url": url, "name": name, "value": "not-for-the-api", "path": path
                        }),
                        Some(&browser.session_id),
                    )
                    .await
                    .unwrap();
            }
            let session = browser.session_id.clone();
            assert_eq!(
                evaluate(
                    &mut browser,
                    &session,
                    "document.querySelector('a[href=\"#save\"]') === null"
                )
                .await,
                true
            );
            let portal = Portal::fixture(base.clone());
            assert!(
                timeout(
                    Duration::from_millis(700),
                    browser.authenticated_cookie(&portal, &base)
                )
                .await
                .is_err()
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 0);
            return_to_portal(&mut browser, &base).await;
            let activation = tokio::spawn(async move {
                sleep(Duration::from_millis(900)).await;
                authorized.store(true, Ordering::SeqCst);
            });
            let cookie = timeout(
                Duration::from_secs(10),
                browser.authenticated_cookie(&portal, &base),
            )
            .await
            .unwrap()
            .unwrap();
            activation.await.unwrap();
            assert!(cookie.to_str().unwrap().contains("session=fixture"));
            assert!(
                cookie
                    .to_str()
                    .unwrap()
                    .contains("csrf_token=fixture-token")
            );
            assert!(cookie.is_sensitive());
            let sessions = SessionStore::fixture();
            sessions.save(&cookie).await.unwrap();
            assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
            assert_eq!(attempts.load(Ordering::SeqCst), 2);

            let rejected = Router::new()
                .fallback(|| async { (StatusCode::FORBIDDEN, "private-upstream-body") });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let rejecting_portal =
                Portal::fixture(format!("http://{}", listener.local_addr().unwrap()));
            let rejected_server =
                tokio::spawn(async { axum::serve(listener, rejected).await.unwrap() });
            let error = browser
                .authenticated_cookie(&rejecting_portal, &base)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private-upstream-body"));
            assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);

            let slow_attempts = Arc::new(AtomicUsize::new(0));
            let observed = slow_attempts.clone();
            let slow = Router::new().fallback(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async {
                    sleep(Duration::from_millis(1500)).await;
                    Json(json!({"relations": []}))
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let slow_portal = Portal::fixture(format!("http://{}", listener.local_addr().unwrap()));
            let slow_server = tokio::spawn(async { axum::serve(listener, slow).await.unwrap() });
            let cancelled_link = browser
                .devtools
                .command(
                    "Runtime.evaluate",
                    json!({"expression": "setTimeout(() => document.querySelector('a[href=\"#cancel\"]').click(), 500); location.hash", "returnByValue": true}),
                    Some(&browser.session_id),
                )
                .await
                .unwrap();
            assert_eq!(cancelled_link["result"]["value"], "");
            assert_eq!(
                browser
                    .authenticated_cookie(&slow_portal, &base)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Interrupted
            );
            assert_eq!(slow_attempts.load(Ordering::SeqCst), 1);
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
            browser.close().await.unwrap();
            assert!(!profile.exists());
            server.abort();
            rejected_server.abort();
            slow_server.abort();
        }

        #[tokio::test]
        #[ignore = "requires installed Chrome or Chromium"]
        async fn chrome_single_login_captures_both_website_scopes_in_one_private_session() {
            let fixture = Router::new()
                .route(
                    "/",
                    get(|| async {
                        let mut response = "myVolkswagen fixture".into_response();
                        for cookie in [
                            "session=connect-fixture; Path=/app/authproxy/vw-no; HttpOnly; SameSite=Lax",
                            "weconnect=shared-fixture; Path=/app/authproxy/vwag-weconnect; HttpOnly; SameSite=Lax",
                            "csrf_token=fixture-token; Path=/; SameSite=Lax",
                        ] {
                            response
                                .headers_mut()
                                .append(header::SET_COOKIE, HeaderValue::from_static(cookie));
                        }
                        response
                    }),
                )
                .route(
                    MYVOLKSWAGEN_PATH,
                    get(|| async { "myVolkswagen fixture" }),
                )
                .route(
                    VEHICLES_PATH,
                    get(|request: Request| async move {
                        let cookie = request.headers()[header::COOKIE].to_str().unwrap();
                        assert!(cookie.contains("session=connect-fixture"));
                        assert!(cookie.contains("weconnect=shared-fixture"));
                        assert!(cookie.contains("csrf_token=fixture-token"));
                        assert_eq!(request.headers()["x-csrf-token"], "fixture-token");
                        assert_eq!(request.headers()["user-id"], "__userId__");
                        assert_eq!(request.headers()["accept-language"], "nb-NO");
                        assert_eq!(request.uri().query(), Some("resourceHost=myvw-vum-prod"));
                        Json(json!({"relations": []}))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async { axum::serve(listener, fixture).await.unwrap() });
            let mut command = chromium_command().unwrap();
            command.arg("--headless=new");
            let mut browser = Browser::open(command, &base).await.unwrap();
            let profile = browser.profile.path().to_owned();
            assert!(!profile.join("DevToolsActivePort").exists());
            timeout(Duration::from_secs(10), async {
                loop {
                    let result = browser
                        .devtools
                        .command(
                            "Network.getCookies",
                            json!({"urls": [format!("{base}{VEHICLES_PATH}")]}),
                            Some(&browser.session_id),
                        )
                        .await
                        .unwrap();
                    if result["cookies"].as_array().unwrap().len() == 2 {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            browser
                .devtools
                .command(
                    "Network.setCookie",
                    json!({"url": format!("{base}/private/"), "name": "unrelated", "value": "not-for-connect", "path": "/private/"}),
                    Some(&browser.session_id),
                )
                .await
                .unwrap();
            return_to_portal(&mut browser, &base).await;
            let client = Portal::fixture(base.clone());
            let cookie = timeout(
                Duration::from_secs(10),
                browser.authenticated_cookie(&client, &base),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(cookie.is_sensitive());
            assert!(!cookie.to_str().unwrap().contains("not-for-connect"));
            let sessions = SessionStore::fixture();
            sessions.save(&cookie).await.unwrap();
            assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
            browser.close().await.unwrap();
            assert!(!profile.exists());
            server.abort();
        }
    }
}
