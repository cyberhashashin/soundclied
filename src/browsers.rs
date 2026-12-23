//! Read SoundCloud's `oauth_token` cookie out of local browser profiles.
//!
//! Firefox stores cookies in plain SQLite; Chromium-family browsers encrypt
//! them on macOS with a key held in the login Keychain (`"<Browser> Safe
//! Storage"`), so reading those shows a one-time system prompt. Safari is not
//! supported (paste the token instead). See `docs/auth.md`.

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

/// The cookie SoundCloud stores the session token in.
pub const TOKEN_COOKIE: &str = "oauth_token";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSource {
    pub browser: String,
    pub profile: PathBuf,
}

#[derive(Debug)]
pub enum BrowserError {
    Io(String),
    Sqlite(String),
    Keychain(String),
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(m) => write!(f, "{m}"),
            Self::Sqlite(m) => write!(f, "cookie database error: {m}"),
            Self::Keychain(m) => write!(f, "keychain error: {m}"),
        }
    }
}

impl std::error::Error for BrowserError {}

/// Cookie stores to scan, in order: Firefox first (plain SQLite, no prompts).
const CHROMIUM_VARIANTS: &[(&str, &str)] = &[
    ("Helium", "net.imput.helium"),
    ("Chrome", "Google/Chrome"),
    ("Brave", "BraveSoftware/Brave-Browser"),
    ("Edge", "Microsoft Edge"),
    ("Chromium", "Chromium"),
];

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Firefox profile directories that contain a `cookies.sqlite`.
pub fn firefox_profiles() -> Vec<PathBuf> {
    firefox_profiles_in(&firefox_bases())
}

pub(crate) fn firefox_bases() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(home) = home() {
        bases.push(home.join("Library/Application Support/Firefox/Profiles"));
        bases.push(home.join(".mozilla/firefox"));
        bases.push(home.join("snap/firefox/common/.mozilla/firefox"));
    }
    // Windows keeps profiles under %APPDATA%. (Chromium browsers there seal
    // their cookies to the browser itself, so only Firefox is read.)
    if let Some(appdata) = std::env::var_os("APPDATA") {
        bases.push(
            PathBuf::from(appdata)
                .join("Mozilla")
                .join("Firefox")
                .join("Profiles"),
        );
    }
    bases
}

pub(crate) fn firefox_profiles_in(bases: &[PathBuf]) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    for base in bases {
        let Ok(entries) = fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir.join("cookies.sqlite").is_file() {
                profiles.push(dir);
            }
        }
    }
    profiles
}

/// Chromium-family profile directories (`<data dir>/Default`, `Profile N`, ...).
pub fn chromium_profiles() -> Vec<(String, PathBuf)> {
    let bases: Vec<(String, PathBuf)> = home()
        .map(|home| {
            CHROMIUM_VARIANTS
                .iter()
                .flat_map(|(name, dir)| {
                    [
                        home.join("Library/Application Support").join(dir),
                        home.join(".config").join(dir),
                    ]
                    .into_iter()
                    .map(|base| (name.to_string(), base))
                })
                .collect()
        })
        .unwrap_or_default();
    chromium_profiles_in(&bases)
}

pub(crate) fn chromium_profiles_in(bases: &[(String, PathBuf)]) -> Vec<(String, PathBuf)> {
    let mut profiles = Vec::new();
    for (name, base) in bases {
        for sub in profile_subdirs(base) {
            if sub.join("Cookies").is_file() {
                profiles.push((name.clone(), sub));
            }
        }
    }
    profiles
}

fn profile_subdirs(base: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if base.join("Default/Cookies").is_file() {
        dirs.push(base.join("Default"));
    }
    let Ok(entries) = fs::read_dir(base) else {
        return dirs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("Cookies").is_file() && !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Search every known browser profile for a SoundCloud session token.
pub fn find_token() -> Result<Option<(String, TokenSource)>, BrowserError> {
    for profile in firefox_profiles() {
        if let Some(token) = firefox_token_in(&profile)? {
            return Ok(Some((
                token,
                TokenSource {
                    browser: "Firefox".into(),
                    profile,
                },
            )));
        }
    }
    for (name, profile) in chromium_profiles() {
        let Some(password) = keychain_password(&format!("{name} Safe Storage")) else {
            continue;
        };
        let key = chromium_key(&password);
        if let Some(token) = chromium_token_in(&profile, &key)? {
            return Ok(Some((
                token,
                TokenSource {
                    browser: name,
                    profile,
                },
            )));
        }
    }
    Ok(None)
}

/// Copy a SQLite database next to itself before reading it: the browser may
/// hold a lock, and a plain file copy is enough for a read-only query.
fn copy_for_read(db: &Path) -> Result<PathBuf, BrowserError> {
    let tmp = std::env::temp_dir().join(format!(
        "soundclied-cookies-{}-{}.sqlite",
        std::process::id(),
        db.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into())
    ));
    fs::copy(db, &tmp).map_err(|e| BrowserError::Io(format!("copy {}: {e}", db.display())))?;
    Ok(tmp)
}

fn open_readonly(path: &Path) -> Result<rusqlite::Connection, BrowserError> {
    rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| BrowserError::Sqlite(e.to_string()))
}

pub(crate) fn firefox_token_in(profile: &Path) -> Result<Option<String>, BrowserError> {
    let db = profile.join("cookies.sqlite");
    if !db.is_file() {
        return Ok(None);
    }
    let tmp = copy_for_read(&db)?;
    let result = (|| -> Result<Option<String>, BrowserError> {
        let conn = open_readonly(&tmp)?;
        let mut stmt = conn
            .prepare(
                "select value from moz_cookies \
                 where name = ?1 and host like '%soundcloud.com' \
                 order by expiry desc limit 1",
            )
            .map_err(|e| BrowserError::Sqlite(e.to_string()))?;
        let token = stmt
            .query_row([TOKEN_COOKIE], |row| row.get::<_, String>(0))
            .ok();
        Ok(token.filter(|t| !t.trim().is_empty()))
    })();
    let _ = fs::remove_file(&tmp);
    result
}

pub(crate) fn chromium_token_in(
    profile: &Path,
    key: &[u8],
) -> Result<Option<String>, BrowserError> {
    let db = profile.join("Cookies");
    if !db.is_file() {
        return Ok(None);
    }
    let tmp = copy_for_read(&db)?;
    let result = (|| -> Result<Option<String>, BrowserError> {
        let conn = open_readonly(&tmp)?;
        let mut stmt = conn
            .prepare(
                "select value, encrypted_value from cookies \
                 where name = ?1 and host_key like '%soundcloud.com' \
                 order by expires_utc desc limit 1",
            )
            .map_err(|e| BrowserError::Sqlite(e.to_string()))?;
        let row = stmt.query_row([TOKEN_COOKIE], |row| {
            let plain: String = row.get(0).unwrap_or_default();
            let encrypted: Vec<u8> = row.get(1).unwrap_or_default();
            Ok((plain, encrypted))
        });
        let Ok((plain, encrypted)) = row else {
            return Ok(None);
        };
        if !plain.trim().is_empty() {
            return Ok(Some(plain));
        }
        Ok(decrypt_chromium_v10(&encrypted, key).filter(|t| !t.trim().is_empty()))
    })();
    let _ = fs::remove_file(&tmp);
    result
}

/// macOS Chromium cookie encryption: AES-128-CBC, IV = 16 spaces, key from
/// PBKDF2-HMAC-SHA1(password, "saltysalt", 1003) where the password is the
/// Keychain item `"<Browser> Safe Storage"`.
pub(crate) fn chromium_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    key
}

pub(crate) fn decrypt_chromium_v10(blob: &[u8], key: &[u8]) -> Option<String> {
    use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

    let data = blob.strip_prefix(b"v10")?;
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return None;
    }
    let iv = [0x20u8; 16];
    let mut buffer = data.to_vec();
    let plain = Aes128CbcDec::new_from_slices(key, &iv)
        .ok()?
        .decrypt_padded::<Pkcs7>(&mut buffer)
        .ok()?;
    String::from_utf8(plain.to_vec()).ok()
}

#[cfg(unix)]
fn keychain_password(service: &str) -> Option<String> {
    let output = Command::new("security")
        .args(["find-generic-password", "-w", "-s", service])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let password = String::from_utf8(output.stdout).ok()?;
    let password = password.trim_end_matches('\n').to_string();
    if password.is_empty() {
        None
    } else {
        Some(password)
    }
}

#[cfg(not(unix))]
fn keychain_password(_service: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("soundclied-browsers-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_firefox_token_from_sqlite() {
        let dir = temp_dir("ff");
        let db = dir.join("cookies.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "create table moz_cookies (id integer primary key, name text, host text, \
             value text, expiry integer);",
        )
        .unwrap();
        conn.execute(
            "insert into moz_cookies (name, host, value, expiry) values \
             ('oauth_token', '.soundcloud.com', 'ff-token', 2000000000), \
             ('sc_anonymous_id', '.soundcloud.com', 'anon', 2000000000), \
             ('oauth_token', '.example.com', 'wrong-host', 2000000000)",
            [],
        )
        .unwrap();
        drop(conn);

        let token = firefox_token_in(&dir).unwrap();
        assert_eq!(token.as_deref(), Some("ff-token"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_firefox_db_is_none() {
        let dir = temp_dir("ff-missing");
        assert!(firefox_token_in(&dir).unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    fn encrypt_v10(plaintext: &[u8], key: &[u8]) -> Vec<u8> {
        use cbc::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
        type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

        let iv = [0x20u8; 16];
        let mut buffer = vec![0u8; plaintext.len() + 16];
        buffer[..plaintext.len()].copy_from_slice(plaintext);
        let encrypted = Aes128CbcEnc::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded::<Pkcs7>(&mut buffer, plaintext.len())
            .unwrap()
            .to_vec();
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&encrypted);
        blob
    }

    #[test]
    fn chromium_v10_roundtrip() {
        let key = chromium_key("test-password");
        let blob = encrypt_v10(b"chromium-token-value", &key);

        assert_eq!(
            decrypt_chromium_v10(&blob, &key).as_deref(),
            Some("chromium-token-value")
        );
        assert_eq!(decrypt_chromium_v10(&blob, &chromium_key("wrong")), None);
        assert_eq!(decrypt_chromium_v10(b"v11nope", &key), None);
    }

    #[test]
    fn reads_chromium_token_from_sqlite() {
        let dir = temp_dir("cr");
        let db = dir.join("Cookies");
        let key = chromium_key("pw");
        let blob = encrypt_v10(b"chromium-token", &key);

        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "create table cookies (host_key text, name text, value text, \
             encrypted_value blob, expires_utc integer);",
        )
        .unwrap();
        conn.execute(
            "insert into cookies (host_key, name, value, encrypted_value, expires_utc) \
             values ('.soundcloud.com', 'oauth_token', '', ?1, 2000000000), \
                    ('.soundcloud.com', 'sc_anonymous_id', 'plain-anon', x'', 1)",
            [&blob],
        )
        .unwrap();
        drop(conn);

        let token = chromium_token_in(&dir, &key).unwrap();
        assert_eq!(token.as_deref(), Some("chromium-token"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_discovery_finds_cookie_dirs() {
        let base = temp_dir("discover");
        let ff = base.join("ff-profile");
        fs::create_dir_all(&ff).unwrap();
        fs::write(ff.join("cookies.sqlite"), b"").unwrap();
        let found = firefox_profiles_in(std::slice::from_ref(&base));
        assert_eq!(found, vec![ff]);

        let cr_base = base.join("cr");
        let cr_default = cr_base.join("Default");
        fs::create_dir_all(&cr_default).unwrap();
        fs::write(cr_default.join("Cookies"), b"").unwrap();
        let found = chromium_profiles_in(&[("Test".into(), cr_base)]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "Test");
        let _ = fs::remove_dir_all(&base);
    }
}
