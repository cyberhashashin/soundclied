//! Secure storage for the logged-in session token (`~/.config/soundclied/auth.json`).
//!
//! The file is written mode 0600, the token is never printed (custom `Debug`
//! redacts it) and `logout` removes the file. Anonymous mode works without it.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::config_dir;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Stored credentials for a SoundCloud session.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct AuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<u64>,
    /// The profile link's handle (`soundcloud.com/<permalink>`); `username`
    /// is the display name, which need not be unique.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permalink: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<u64>,
}

/// Never let the token reach a log line.
impl fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthToken")
            .field("access_token", &"<redacted>")
            .field("username", &self.username)
            .field("user_id", &self.user_id)
            .field("permalink", &self.permalink)
            .field("plan", &self.plan)
            .field("saved_at", &self.saved_at)
            .finish()
    }
}

impl AuthToken {
    pub fn new(access_token: String) -> Self {
        Self {
            access_token,
            saved_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs()),
            ..Default::default()
        }
    }
}

/// `~/.config/soundclied/auth.json`.
pub fn auth_path() -> PathBuf {
    config_dir().join("auth.json")
}

pub fn read_auth() -> Option<AuthToken> {
    read_auth_at(&auth_path())
}

pub(crate) fn read_auth_at(path: &Path) -> Option<AuthToken> {
    let raw = fs::read_to_string(path).ok()?;
    let token: AuthToken = serde_json::from_str(&raw).ok()?;
    if token.access_token.trim().is_empty() {
        return None;
    }
    Some(token)
}

pub fn write_auth(token: &AuthToken) -> io::Result<()> {
    write_auth_at(&auth_path(), token)
}

pub(crate) fn write_auth_at(path: &Path, token: &AuthToken) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&tmp)?;
    file.write_all(serde_json::to_string_pretty(token)?.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Marker written when the user skips the sign-in overlay, so it does not
/// auto-open on every launch (the `L` key still opens it).
pub fn signin_dismissed() -> bool {
    signin_marker_path().is_file()
}

pub fn dismiss_signin() -> io::Result<()> {
    let path = signin_marker_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, b"skipped\n")
}

fn signin_marker_path() -> PathBuf {
    config_dir().join("signin_dismissed")
}

pub fn clear_auth() -> io::Result<()> {
    clear_auth_at(&auth_path())
}

pub(crate) fn clear_auth_at(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "soundclied-auth-{}-{}.json",
            name,
            std::process::id()
        ))
    }

    #[test]
    fn roundtrip_and_clear() {
        let path = temp_path("roundtrip");
        let _ = fs::remove_file(&path);
        let mut token = AuthToken::new("secret-token".into());
        token.username = Some("tester".into());
        write_auth_at(&path, &token).unwrap();
        let read = read_auth_at(&path).unwrap();
        assert_eq!(read.access_token, "secret-token");
        assert_eq!(read.username.as_deref(), Some("tester"));
        clear_auth_at(&path).unwrap();
        assert!(read_auth_at(&path).is_none());
        clear_auth_at(&path).unwrap(); // idempotent
    }

    #[cfg(unix)]
    #[test]
    fn file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_path("perms");
        let _ = fs::remove_file(&path);
        write_auth_at(&path, &AuthToken::new("t".into())).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token file must be 0600");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn debug_redacts_the_token() {
        let token = AuthToken::new("super-secret-value".into());
        let debug = format!("{token:?}");
        assert!(!debug.contains("super-secret-value"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn empty_or_missing_file_is_none() {
        let path = temp_path("empty");
        let _ = fs::remove_file(&path);
        assert!(read_auth_at(&path).is_none());
        fs::write(&path, "{\"access_token\":\"  \"}").unwrap();
        assert!(read_auth_at(&path).is_none());
        let _ = fs::remove_file(&path);
    }
}
