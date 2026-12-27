//! Read SoundCloud's `oauth_token` cookie out of local browser profiles.
//!
//! Firefox stores cookies in plain SQLite and Safari in a small binary file;
//! Chromium-family browsers encrypt them on macOS with a key held in the login
//! Keychain (`"<Browser> Safe Storage"`), so reading those shows a one-time
//! system prompt. macOS may ask for Full Disk Access first. See `docs/auth.md`.

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

use crate::default_browser::{DefaultBrowser, Family};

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

/// Chromium-family browsers: display name, data folder, and whose "Safe
/// Storage" key the Keychain holds.
const CHROMIUM_VARIANTS: &[(&str, &str, &str)] = &[
    ("Helium", "net.imput.helium", "Helium"),
    ("Chrome", "Google/Chrome", "Chrome"),
    ("Brave", "BraveSoftware/Brave-Browser", "Brave"),
    ("Edge", "Microsoft Edge", "Microsoft Edge"),
    ("Vivaldi", "Vivaldi", "Vivaldi"),
    ("Opera", "com.operasoftware.Opera", "Opera"),
    ("Arc", "Arc/User Data", "Arc"),
    ("Chromium", "Chromium", "Chromium"),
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

/// The folder of Safari's cookie file (macOS; its default profile).
fn safari_base() -> Option<PathBuf> {
    home().map(|home| home.join("Library/Containers/com.apple.Safari/Data/Library/Cookies"))
}

/// Chromium-family profile directories (`<data dir>/Default`, `Profile N`, ...).
pub fn chromium_profiles() -> Vec<(String, PathBuf)> {
    chromium_profiles_in(&chromium_bases())
}

fn chromium_bases() -> Vec<(String, PathBuf)> {
    home()
        .map(|home| {
            CHROMIUM_VARIANTS
                .iter()
                .flat_map(|(name, dir, _)| {
                    [
                        home.join("Library/Application Support").join(dir),
                        home.join(".config").join(dir),
                    ]
                    .into_iter()
                    .map(|base| (name.to_string(), base))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Browsers that are present but whose data the system refuses to show us.
/// macOS guards other apps' folders until the terminal has Full Disk Access;
/// without this check a blocked browser looks the same as a signed-out one.
/// With a known default browser only that one matters: it has the sign-in page.
pub fn blocked_browsers(default: Option<&DefaultBrowser>) -> Vec<String> {
    let mut bases: Vec<(String, PathBuf)> = firefox_bases()
        .into_iter()
        .map(|base| ("Firefox".to_string(), base))
        .collect();
    bases.extend(safari_base().map(|base| ("Safari".to_string(), base)));
    bases.extend(chromium_bases());
    if let Some(default) = default {
        bases.retain(|(name, _)| name == default.name);
    }
    blocked_browsers_in(&bases)
}

pub(crate) fn blocked_browsers_in(bases: &[(String, PathBuf)]) -> Vec<String> {
    let mut blocked = Vec::new();
    for (name, base) in bases {
        let denied =
            fs::read_dir(base).is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied);
        if denied && !blocked.contains(name) {
            blocked.push(name.clone());
        }
    }
    blocked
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
    // A folder we may not list holds cookies we may not read either.
    let Ok(entries) = fs::read_dir(base) else {
        return dirs;
    };
    if base.join("Default/Cookies").is_file() {
        dirs.push(base.join("Default"));
    }
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("Cookies").is_file() && !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Search the browser profiles for a SoundCloud session token, passing over
/// the `rejected` ones: an expired session in one browser must not hide a live
/// one in the next. The default browser goes first, then the ones that open
/// without a Keychain prompt.
pub fn find_token(
    rejected: &[String],
    default: Option<&DefaultBrowser>,
) -> Result<Option<(String, TokenSource)>, BrowserError> {
    let usable = |token: &String| !rejected.contains(token);
    for name in search_order(default) {
        let found = match name {
            "Firefox" => find_in_firefox(&usable)?,
            "Safari" => find_in_safari(&usable),
            _ => find_in_chromium(name, &usable)?,
        };
        if let Some((token, profile)) = found {
            let browser = name.to_string();
            return Ok(Some((token, TokenSource { browser, profile })));
        }
    }
    Ok(None)
}

/// The browsers to look in. When the default is a Chromium browser, the others
/// of its kind are left out: each would ask for the Keychain, and the user is
/// signing in to the default one.
fn search_order(default: Option<&DefaultBrowser>) -> Vec<&'static str> {
    let mut order: Vec<&str> = default.map(|browser| browser.name).into_iter().collect();
    let mut rest = vec!["Firefox", "Safari"];
    if default.is_none_or(|browser| browser.family != Family::Chromium) {
        rest.extend(CHROMIUM_VARIANTS.iter().map(|(name, ..)| *name));
    }
    rest.retain(|name| !order.contains(name));
    order.extend(rest);
    order
}

type Found = Option<(String, PathBuf)>;

fn find_in_firefox(usable: &impl Fn(&String) -> bool) -> Result<Found, BrowserError> {
    for profile in firefox_profiles() {
        if let Some(token) = firefox_token_in(&profile)?.filter(usable) {
            return Ok(Some((token, profile)));
        }
    }
    Ok(None)
}

fn find_in_safari(usable: &impl Fn(&String) -> bool) -> Found {
    let profile = safari_base()?;
    let token = safari_token_in(&profile).filter(usable)?;
    Some((token, profile))
}

fn find_in_chromium(name: &str, usable: &impl Fn(&String) -> bool) -> Result<Found, BrowserError> {
    let Some((.., key_name)) = CHROMIUM_VARIANTS.iter().find(|(known, ..)| *known == name) else {
        return Ok(None);
    };
    for (_, profile) in chromium_profiles().iter().filter(|(of, _)| of == name) {
        let Some(password) = keychain_password(&format!("{key_name} Safe Storage")) else {
            return Ok(None);
        };
        let key = chromium_key(&password);
        if let Some(token) = chromium_token_in(profile, &key)?.filter(usable) {
            return Ok(Some((token, profile.clone())));
        }
    }
    Ok(None)
}

/// `path` with `suffix` appended to its file name (SQLite's side files).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Copy a SQLite database to a temporary file before reading it: the browser
/// may hold a lock, and a plain file copy is enough for a read-only query.
/// The write-ahead log comes along, as it holds the newest cookies. It goes
/// first: a checkpoint in between then only repeats what the database has.
/// Remove the copy with [`remove_copy`].
fn copy_for_read(db: &Path) -> Result<PathBuf, BrowserError> {
    let tmp = std::env::temp_dir().join(format!(
        "soundclied-cookies-{}-{}.sqlite",
        std::process::id(),
        db.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into())
    ));
    // Best effort: most databases have no log.
    let _ = fs::copy(with_suffix(db, "-wal"), with_suffix(&tmp, "-wal"));
    if let Err(err) = fs::copy(db, &tmp) {
        remove_copy(&tmp);
        return Err(BrowserError::Io(format!("copy {}: {err}", db.display())));
    }
    Ok(tmp)
}

fn remove_copy(tmp: &Path) {
    for path in [
        tmp.to_path_buf(),
        with_suffix(tmp, "-wal"),
        with_suffix(tmp, "-shm"),
    ] {
        let _ = fs::remove_file(path);
    }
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
    remove_copy(&tmp);
    result
}

pub(crate) fn safari_token_in(dir: &Path) -> Option<String> {
    safari_token(&fs::read(dir.join("Cookies.binarycookies")).ok()?)
}

/// The SoundCloud token in a `Cookies.binarycookies` file, the longest-lived
/// one if there are several. `None` for anything malformed.
///
/// Layout: `cook`, page count and page sizes (big endian), then the pages. A
/// page is a 4-byte tag, its cookie count and their offsets (little endian).
/// A cookie holds, from its own start, the offsets of its domain (16), name
/// (20) and value (28), NUL-terminated, and its expiry as an f64 (40).
fn safari_token(data: &[u8]) -> Option<String> {
    let bytes = |data: &[u8], at: usize| -> Option<[u8; 4]> {
        data.get(at..at.checked_add(4)?)?.try_into().ok()
    };
    let be = |data: &[u8], at| bytes(data, at).map(|b| u32::from_be_bytes(b) as usize);
    let le = |data: &[u8], at| bytes(data, at).map(|b| u32::from_le_bytes(b) as usize);
    let text = |cookie: &[u8], field| -> Option<String> {
        let rest = cookie.get(le(cookie, field)?..)?;
        let end = rest.iter().position(|b| *b == 0)?;
        String::from_utf8(rest[..end].to_vec()).ok()
    };

    if !data.starts_with(b"cook") {
        return None;
    }
    let pages = be(data, 4)?;
    let mut start = pages.checked_mul(4)?.checked_add(8)?;
    let mut best: Option<(f64, String)> = None;
    for index in 0..pages {
        let end = start.checked_add(be(data, 8 + index * 4)?)?;
        let page = data.get(start..end)?;
        start = end;
        for slot in 0..le(page, 4)? {
            let cookie = page.get(le(page, 8 + slot * 4)?..)?;
            let host = text(cookie, 16)?;
            let host = host.trim_start_matches('.');
            if text(cookie, 20)? != TOKEN_COOKIE
                || !(host == "soundcloud.com" || host.ends_with(".soundcloud.com"))
            {
                continue;
            }
            let expiry = f64::from_le_bytes(cookie.get(40..48)?.try_into().ok()?);
            let value = text(cookie, 28)?;
            if !value.trim().is_empty() && best.as_ref().is_none_or(|(e, _)| expiry > *e) {
                best = Some((expiry, value));
            }
        }
    }
    best.map(|(_, value)| value)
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
        let hashed = cookie_schema_version(&conn) >= HOST_HASH_SCHEMA;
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
        Ok(decrypt_chromium_v10(&encrypted, key, hashed).filter(|t| !t.trim().is_empty()))
    })();
    remove_copy(&tmp);
    result
}

/// From this cookie schema on (Chrome 130), the encrypted plaintext starts
/// with the SHA-256 of the cookie's host.
const HOST_HASH_SCHEMA: i64 = 24;
const HOST_HASH_LEN: usize = 32;

/// `meta.version` of a Chromium cookie database (stored as text), 0 if absent.
fn cookie_schema_version(conn: &rusqlite::Connection) -> i64 {
    conn.query_row(
        "select cast(value as integer) from meta where key = 'version'",
        [],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

/// macOS Chromium cookie encryption: AES-128-CBC, IV = 16 spaces, key from
/// PBKDF2-HMAC-SHA1(password, "saltysalt", 1003) where the password is the
/// Keychain item `"<Browser> Safe Storage"`.
pub(crate) fn chromium_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    key
}

/// `hashed`: the value follows a host hash (see [`HOST_HASH_SCHEMA`]).
pub(crate) fn decrypt_chromium_v10(blob: &[u8], key: &[u8], hashed: bool) -> Option<String> {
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
    let value = if hashed {
        plain.get(HOST_HASH_LEN..)?
    } else {
        plain
    };
    String::from_utf8(value.to_vec()).ok()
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

    #[test]
    fn the_default_browser_is_searched_first() {
        let default = |name, family| DefaultBrowser {
            name,
            family,
            command: Vec::new(),
        };
        // No Keychain prompts for browsers the user is not signing in to.
        assert_eq!(
            search_order(Some(&default("Brave", Family::Chromium))),
            ["Brave", "Firefox", "Safari"]
        );
        let order = search_order(Some(&default("Safari", Family::Safari)));
        assert_eq!(order[..3], ["Safari", "Firefox", "Helium"]);
        let order = search_order(None);
        assert_eq!(order[..2], ["Firefox", "Safari"]);
        assert_eq!(order.len(), 2 + CHROMIUM_VARIANTS.len());
    }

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

    /// Firefox keeps recent writes in `cookies.sqlite-wal` while it runs: a
    /// sign-in from a moment ago is only there.
    #[test]
    fn reads_firefox_token_still_in_the_write_ahead_log() {
        let dir = temp_dir("ff-wal");
        let conn = rusqlite::Connection::open(dir.join("cookies.sqlite")).unwrap();
        conn.execute_batch(
            "pragma journal_mode = wal; pragma wal_autocheckpoint = 0; \
             create table moz_cookies (id integer primary key, name text, host text, \
             value text, expiry integer); \
             pragma wal_checkpoint(truncate); \
             insert into moz_cookies (name, host, value, expiry) values \
             ('oauth_token', '.soundcloud.com', 'fresh-token', 2000000000);",
        )
        .unwrap();

        // `conn` stays open, as a running Firefox would keep it.
        let token = firefox_token_in(&dir).unwrap();
        assert_eq!(token.as_deref(), Some("fresh-token"));
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_firefox_db_is_none() {
        let dir = temp_dir("ff-missing");
        assert!(firefox_token_in(&dir).unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The fixture was written by macOS itself (`HTTPCookieStorage`): two
    /// pages, with an `oauth_token` of another site that lives longer.
    const SAFARI_COOKIES: &[u8] = include_bytes!("../tests/fixtures/safari.binarycookies");

    #[test]
    fn reads_safari_token() {
        let dir = temp_dir("safari");
        assert_eq!(safari_token_in(&dir), None);
        fs::write(dir.join("Cookies.binarycookies"), SAFARI_COOKIES).unwrap();
        assert_eq!(
            safari_token_in(&dir).as_deref(),
            Some("sample-safari-token")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_safari_files_never_panic() {
        for len in 0..SAFARI_COOKIES.len() {
            let _ = safari_token(&SAFARI_COOKIES[..len]);
        }
        for at in 0..SAFARI_COOKIES.len() {
            let mut data = SAFARI_COOKIES.to_vec();
            data[at] = 0xff;
            let _ = safari_token(&data);
        }
        assert_eq!(safari_token(b"not a cookie file"), None);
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
            decrypt_chromium_v10(&blob, &key, false).as_deref(),
            Some("chromium-token-value")
        );
        assert_eq!(
            decrypt_chromium_v10(&blob, &chromium_key("wrong"), false),
            None
        );
        assert_eq!(decrypt_chromium_v10(b"v11nope", &key, false), None);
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

    /// Chrome 130+ (schema 24) puts SHA-256(host) before the value; those
    /// bytes are not UTF-8, so leaving them in lost the token.
    #[test]
    fn reads_chromium_token_behind_a_host_hash() {
        let dir = temp_dir("cr24");
        let key = chromium_key("pw");
        let mut plain = vec![0xffu8; HOST_HASH_LEN];
        plain.extend_from_slice(b"hashed-token");
        let blob = encrypt_v10(&plain, &key);

        let conn = rusqlite::Connection::open(dir.join("Cookies")).unwrap();
        conn.execute_batch(
            "create table meta (key longvarchar not null unique primary key, value longvarchar); \
             insert into meta (key, value) values ('version', '24'); \
             create table cookies (host_key text, name text, value text, \
             encrypted_value blob, expires_utc integer);",
        )
        .unwrap();
        conn.execute(
            "insert into cookies (host_key, name, value, encrypted_value, expires_utc) \
             values ('.soundcloud.com', 'oauth_token', '', ?1, 2000000000)",
            [&blob],
        )
        .unwrap();
        drop(conn);

        let token = chromium_token_in(&dir, &key).unwrap();
        assert_eq!(token.as_deref(), Some("hashed-token"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_browser_folders_are_reported_as_blocked() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir("blocked");
        let (open, shut) = (base.join("open"), base.join("shut"));
        fs::create_dir_all(&open).unwrap();
        fs::create_dir_all(shut.join("Default")).unwrap();
        fs::write(shut.join("Default/Cookies"), b"").unwrap();
        // Listable by nobody, but paths inside still resolve: what macOS does.
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o100)).unwrap();
        // Root ignores permission bits, so there is nothing to observe there.
        let enforced = fs::read_dir(&shut).is_err();

        let bases = [
            ("Open".to_string(), open),
            ("Shut".to_string(), shut.clone()),
            ("Shut".to_string(), shut.clone()),
            ("Missing".to_string(), base.join("missing")),
        ];
        let blocked = blocked_browsers_in(&bases);
        let profiles = chromium_profiles_in(&bases);
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&base);
        if enforced {
            assert_eq!(blocked, vec!["Shut".to_string()]);
            assert!(profiles.is_empty());
        }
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
