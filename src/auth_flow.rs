//! Shared login flows used by the CLI (`scl login`) and the interactive shell.
//!
//! Both routes end the same way: validate the token against api-v2 `/me`,
//! store it (0600) and return the populated [`AuthToken`].

use std::time::Duration;

use crate::api::{ApiError, Client};
use crate::auth::{self, AuthToken};
use crate::browsers::{self, BrowserError};
use crate::default_browser::{self, DefaultBrowser, Family};
use crate::sign_in_window::SignInWindow;

pub const SIGNIN_URL: &str = "https://soundcloud.com/signin";
pub const BROWSER_TIMEOUT: Duration = Duration::from_secs(300);
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum LoginError {
    /// The token was rejected (expired or anonymous session).
    Unauthorized,
    /// No browser session appeared before the timeout.
    Timeout,
    /// Nothing appeared, and the system kept these browsers' data from us.
    Blocked(Vec<String>),
    /// The API could not be reached.
    Api(ApiError),
    /// Reading browser profiles failed.
    Browsers(BrowserError),
    /// The browser could not be opened at all.
    NoBrowser(String),
    /// The sign-in window was closed before there was a session.
    WindowClosed,
    /// Ctrl-C while waiting.
    Cancelled,
    /// Storing the token failed.
    Storage(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => write!(
                f,
                "the token was rejected by SoundCloud (expired or anonymous session) — try again"
            ),
            Self::Timeout => write!(
                f,
                "timed out waiting for a browser session — sign in and try again, or paste a token"
            ),
            Self::Blocked(names) => write!(f, "{}", blocked_message(names)),
            Self::Api(err) => write!(f, "{err}"),
            Self::Browsers(err) => write!(f, "{err}"),
            Self::NoBrowser(err) => write!(
                f,
                "could not open a browser ({err}) — open {SIGNIN_URL} yourself and paste the token"
            ),
            Self::WindowClosed => write!(
                f,
                "the window was closed before you were signed in — try again, or paste a token"
            ),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Storage(err) => write!(f, "could not store the session: {err}"),
        }
    }
}

impl std::error::Error for LoginError {}

impl From<ApiError> for LoginError {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::Unauthorized => Self::Unauthorized,
            other => Self::Api(other),
        }
    }
}

impl From<std::io::Error> for LoginError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<BrowserError> for LoginError {
    fn from(err: BrowserError) -> Self {
        Self::Browsers(err)
    }
}

fn blocked_message(names: &[String]) -> String {
    let names = names.join(", ");
    if cfg!(target_os = "macos") {
        format!(
            "macOS is blocking scl from reading {names} — allow your terminal in System Settings \
             → Privacy & Security → Full Disk Access, reopen it and log in again, or paste a token"
        )
    } else {
        format!("no permission to read {names} — paste a token instead")
    }
}

/// Validate a token against `/me`, store it and return the session record.
pub async fn login_with_token(client: &Client, token: String) -> Result<AuthToken, LoginError> {
    client.set_auth_token(Some(token.clone()));
    let user = match client.me().await {
        Ok(user) => user,
        Err(err) => {
            client.set_auth_token(None);
            return Err(err.into());
        }
    };
    let mut stored = AuthToken::new(token);
    stored.username = Some(user.username.clone());
    stored.user_id = Some(user.id);
    stored.permalink = user.permalink.clone();
    stored.plan = user.plan.clone();
    auth::write_auth(&stored)?;
    Ok(stored)
}

/// Open SoundCloud sign-in in the default browser and wait for the session,
/// then validate it and store it.
///
/// Where the browser's cookies can be read, the page opens in the everyday
/// browser. Chromium browsers seal theirs outside macOS, so there the page
/// opens in a window of its own (see [`crate::sign_in_window`]).
///
/// `on_status` receives short progress lines (used by the shell).
pub async fn login_with_browser<F>(
    client: &Client,
    on_status: &mut F,
) -> Result<AuthToken, LoginError>
where
    F: FnMut(&str) + Send,
{
    let default = tokio::task::spawn_blocking(default_browser::detect)
        .await
        .unwrap_or_default();
    if let Some(browser) = &default
        && !cfg!(target_os = "macos")
        && browser.family == Family::Chromium
    {
        match SignInWindow::open(&browser.command, SIGNIN_URL) {
            Ok(window) => return login_in_window(client, browser, window, on_status).await,
            Err(err) => on_status(&format!("could not start {} ({err})", browser.name)),
        }
    }

    let name = default.as_ref().map_or("the browser", |found| found.name);
    on_status(&format!("opening {name}…"));
    if let Err(err) = open_browser(SIGNIN_URL) {
        return Err(LoginError::NoBrowser(err.to_string()));
    }
    on_status("waiting for you to finish signing in…");
    // Say so now: a blocked browser never yields a session, however long we wait.
    let expected = default.clone();
    let blocked =
        tokio::task::spawn_blocking(move || browsers::blocked_browsers(expected.as_ref()))
            .await
            .unwrap_or_default();
    if !blocked.is_empty() {
        on_status(&blocked_message(&blocked));
    }

    let deadline = tokio::time::Instant::now() + BROWSER_TIMEOUT;
    let mut rejected: Vec<String> = Vec::new();
    loop {
        // Cookie reads touch SQLite and (for Chromium) the Keychain: keep them
        // off the async worker.
        let known = rejected.clone();
        let expected = default.clone();
        let found =
            tokio::task::spawn_blocking(move || browsers::find_token(&known, expected.as_ref()))
                .await
                .map_err(|err| LoginError::NoBrowser(err.to_string()))??;
        if let Some((token, source)) = found {
            on_status(&format!("found a session in {}", source.browser));
            match login_with_token(client, token.clone()).await {
                Ok(stored) => return Ok(stored),
                // A stale token must not abort the flow: look at the other
                // browsers right away, then wait for a new one.
                Err(LoginError::Unauthorized) => {
                    on_status("that session was already expired — still looking…");
                    rejected.push(token);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(if blocked.is_empty() {
                LoginError::Timeout
            } else {
                LoginError::Blocked(blocked)
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Wait for the user to sign in in `scl`'s own window. However this ends, the
/// window goes away and its profile, which holds the session, is deleted.
async fn login_in_window<F>(
    client: &Client,
    browser: &DefaultBrowser,
    mut window: SignInWindow,
    on_status: &mut F,
) -> Result<AuthToken, LoginError>
where
    F: FnMut(&str) + Send,
{
    on_status(&format!(
        "opened a {} window just for signing in; it closes by itself afterwards",
        browser.name
    ));
    on_status("waiting for you to finish signing in…");
    let wait = async {
        let mut rejected: Vec<String> = Vec::new();
        loop {
            match window.token().await {
                Err(_) => return Err(LoginError::WindowClosed),
                Ok(Some(token)) if !rejected.contains(&token) => {
                    match login_with_token(client, token.clone()).await {
                        Err(LoginError::Unauthorized) => rejected.push(token),
                        done => return done,
                    }
                }
                Ok(_) => {}
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    };
    let result = tokio::select! {
        result = tokio::time::timeout(BROWSER_TIMEOUT, wait) => {
            result.unwrap_or(Err(LoginError::Timeout))
        }
        _ = tokio::signal::ctrl_c() => Err(LoginError::Cancelled),
    };
    window.close().await;
    result
}

pub fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(target_os = "windows") {
        // Not `cmd /C start`: cmd would split the URL at every `&`.
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler").arg(url);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    // Browsers launched by xdg-open like to log to the terminal: keep that
    // off the full-screen UI.
    if crate::tui::active() {
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "browser exited with {status}"
        )))
    }
}
