//! A browser window of its own for signing in.
//!
//! On Linux and Windows, Chromium browsers seal their cookies so that other
//! programs cannot read them. So `scl` leaves the everyday profile alone and
//! starts the browser with a fresh, temporary one, which it may talk to over
//! the DevTools protocol (Chrome refuses that for the everyday profile). The
//! user signs in there, `scl` asks the browser for the session cookie, and
//! the window and its profile are deleted.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::browsers::TOKEN_COOKIE;

/// How long the browser may take to answer one question.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long it may take to close after being asked to.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Unanswered questions, once the program has ended, that mean the window is
/// gone. More than one, since some browsers start through a short-lived launcher.
const MISSES_WHEN_CLOSED: u32 = 3;

pub struct SignInWindow {
    child: Child,
    port: u16,
    profile: PathBuf,
    http: reqwest::Client,
    misses: u32,
}

/// The user closed the window.
#[derive(Debug, PartialEq, Eq)]
pub struct Closed;

impl SignInWindow {
    /// Start the browser `command` on `url` with an empty profile.
    pub fn open(command: &[String], url: &str) -> io::Result<Self> {
        let (program, first_args) = command
            .split_first()
            .ok_or_else(|| io::Error::other("no command to start the browser"))?;
        let http = reqwest::Client::builder()
            // Never send questions for this computer to a proxy.
            .no_proxy()
            .timeout(ANSWER_TIMEOUT)
            .build()
            .map_err(io::Error::other)?;
        let profile = profile_dir(command);
        remove_profile(&profile);
        create_private_dir(&profile)?;
        let port = free_port()?;
        let child = Command::new(program)
            .args(first_args)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("--remote-debugging-port={port}"))
            .args(["--no-first-run", "--no-default-browser-check"])
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .inspect_err(|_| remove_profile(&profile))?;
        Ok(Self {
            child,
            port,
            profile,
            http,
            misses: 0,
        })
    }

    /// The session token, once the user has signed in.
    pub async fn token(&mut self) -> Result<Option<String>, Closed> {
        if let Some(answer) = self.ask("Storage.getCookies", json!({})).await {
            self.misses = 0;
            return Ok(session_token(&answer));
        }
        // No answer: still starting, or gone.
        if matches!(self.child.try_wait(), Ok(None)) {
            return Ok(None);
        }
        self.misses += 1;
        if self.misses >= MISSES_WHEN_CLOSED {
            Err(Closed)
        } else {
            Ok(None)
        }
    }

    /// Close the window and delete its profile.
    pub async fn close(mut self) {
        self.ask("Browser.close", json!({})).await;
        let deadline = tokio::time::Instant::now() + CLOSE_TIMEOUT;
        while matches!(self.child.try_wait(), Ok(None)) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Dropping it ends what is left and removes the profile.
    }

    /// Ask the browser one thing over the DevTools protocol.
    async fn ask(&self, method: &str, params: Value) -> Option<Value> {
        tokio::time::timeout(ANSWER_TIMEOUT, async {
            let about: Value = self
                .http
                .get(format!("http://127.0.0.1:{}/json/version", self.port))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            let address = about["webSocketDebuggerUrl"].as_str()?;
            let (mut socket, _) = tokio_tungstenite::connect_async(address).await.ok()?;
            let question = json!({"id": 1, "method": method, "params": params});
            socket
                .send(Message::text(question.to_string()))
                .await
                .ok()?;
            while let Some(Ok(message)) = socket.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                match serde_json::from_str::<Value>(text) {
                    Ok(mut answer) if answer["id"] == 1 => return Some(answer["result"].take()),
                    _ => {}
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }
}

impl Drop for SignInWindow {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_profile(&self.profile);
    }
}

fn session_token(answer: &Value) -> Option<String> {
    answer["cookies"].as_array()?.iter().find_map(|cookie| {
        let domain = cookie["domain"].as_str()?.trim_start_matches('.');
        let ours = domain == "soundcloud.com" || domain.ends_with(".soundcloud.com");
        let value = cookie["value"].as_str()?.trim();
        (ours && cookie["name"] == TOKEN_COOKIE && !value.is_empty()).then(|| value.to_string())
    })
}

/// Where the window's profile goes: `scl`'s own folder, except for browsers
/// from a snap or Flatpak, which may only write inside theirs.
fn profile_dir(command: &[String]) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    profile_dir_in(command, home.as_deref())
        .unwrap_or_else(|| crate::config::config_dir().join("sign-in-window"))
}

fn profile_dir_in(command: &[String], home: Option<&Path>) -> Option<PathBuf> {
    let program = command.first()?;
    if let Some(snap) = program.strip_prefix("/snap/bin/") {
        return Some(home?.join("snap").join(snap).join("common/scl-sign-in"));
    }
    if program == "flatpak" || program.ends_with("/flatpak") {
        let app = command
            .iter()
            .skip_while(|word| *word != "run")
            .skip(1)
            .find(|word| !word.starts_with('-'))?;
        return Some(home?.join(".var/app").join(app).join("data/scl-sign-in"));
    }
    None
}

/// The profile holds a live session for as long as the window is open.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// The browser's last processes can still be writing for a moment.
fn remove_profile(profile: &Path) {
    for _ in 0..20 {
        match std::fs::remove_dir_all(profile) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => return,
        }
    }
}

/// A port nobody uses. Chrome could pick one itself (port 0), but it then
/// presents itself to websites as remote-controlled, and Google refuses to
/// sign people in to such a browser.
fn free_port() -> io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_soundclouds_session_cookie_counts() {
        let cookie = |name: &str, domain: &str, value: &str| json!({"name": name, "domain": domain, "value": value});
        let answer = |cookies: &[Value]| json!({ "cookies": cookies });
        let others = [
            cookie("oauth_token", "example.com", "no"),
            cookie("oauth_token", "notsoundcloud.com", "no"),
            cookie("sc_anonymous_id", ".soundcloud.com", "no"),
            cookie("oauth_token", ".soundcloud.com", ""),
        ];
        assert_eq!(session_token(&answer(&others)), None);
        let mut all = others.to_vec();
        all.push(cookie("oauth_token", ".soundcloud.com", "2-token"));
        assert_eq!(session_token(&answer(&all)).as_deref(), Some("2-token"));
        assert_eq!(session_token(&Value::Null), None);
    }

    #[test]
    fn packaged_browsers_keep_the_profile_in_their_own_folder() {
        let dir = |words: &[&str]| {
            let command: Vec<String> = words.iter().map(|word| word.to_string()).collect();
            profile_dir_in(&command, Some(Path::new("/home/nova")))
        };
        assert_eq!(dir(&["/usr/bin/google-chrome-stable"]), None);
        assert_eq!(
            dir(&["/snap/bin/chromium"]),
            Some("/home/nova/snap/chromium/common/scl-sign-in".into())
        );
        assert_eq!(
            dir(&[
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "com.brave.Browser"
            ]),
            Some("/home/nova/.var/app/com.brave.Browser/data/scl-sign-in".into())
        );
    }

    fn installed_chrome() -> Option<String> {
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .map(str::to_string)
    }

    /// The whole round trip with a real browser, but a made-up session and no
    /// website: `cargo test real_browser -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome"]
    async fn real_browser_hands_over_the_session_and_leaves_nothing_behind() {
        let chrome = installed_chrome().expect("Chrome is installed");
        let command = [
            chrome,
            "--headless=new".to_string(),
            "--disable-background-networking".to_string(),
        ];
        let mut window = SignInWindow::open(&command, "about:blank").expect("open the window");
        let profile = window.profile.clone();

        let cookie = json!({"cookies": [{
            "name": TOKEN_COOKIE, "value": "2-made-up", "domain": ".soundcloud.com", "path": "/",
        }]});
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while window
            .ask("Storage.setCookies", cookie.clone())
            .await
            .is_none()
        {
            assert!(tokio::time::Instant::now() < deadline, "no answer");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(window.token().await, Ok(Some("2-made-up".to_string())));
        assert!(profile.is_dir());

        window.close().await;
        assert!(!profile.exists(), "the profile was left behind");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome"]
    async fn real_browser_closed_by_the_user_is_noticed() {
        let command = [
            installed_chrome().expect("Chrome is installed"),
            "--headless=new".to_string(),
        ];
        let mut window = SignInWindow::open(&command, "about:blank").expect("open the window");
        window.child.kill().expect("end the browser");
        let mut answers = Vec::new();
        for _ in 0..MISSES_WHEN_CLOSED {
            answers.push(window.token().await);
        }
        assert_eq!(answers.last(), Some(&Err(Closed)), "{answers:?}");
    }
}
