//! Config and cache paths for soundclied.
//!
//! Everything lives under `$XDG_CONFIG_HOME/soundclied` (default
//! `~/.config/soundclied`). Secret-ish files are written with mode 0600.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use serde::Deserialize;

use crate::theme::Theme;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Root config directory, created on demand: `$XDG_CONFIG_HOME/soundclied`,
/// else `~/.config/soundclied`, and `%APPDATA%\soundclied` on Windows (which
/// has no `HOME`).
pub fn config_dir() -> PathBuf {
    // Unit tests save sessions and settings: never into the developer's own.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("soundclied-test-config-{}", std::process::id()));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("soundclied");
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(appdata).join("soundclied");
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join(".config").join("soundclied")
}

/// Where the scraped web-player `client_id` is cached (mode 0600).
pub fn client_id_path() -> PathBuf {
    config_dir().join("client_id")
}

/// User configuration file (`config.toml`).
pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// User configuration; every field is optional, defaults match SoundCloud.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub api: ApiConfig,
    pub theme: ThemeConfig,
    pub player: PlayerConfig,
    pub settings: SettingsConfig,
}

/// Toggles from the `/settings` page. `None` means "not set" (use the default).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SettingsConfig {
    pub player_bar: Option<bool>,
    pub suggestions: Option<bool>,
    pub shimmer: Option<bool>,
    /// Fetch and render cover art / avatars in views (off = text-only, no
    /// image downloads).
    pub cover_art: Option<bool>,
    /// Let an active `/play <song>` radio keep extending itself with
    /// related tracks.
    pub radio: Option<bool>,
    /// How many recently-played tracks to remember (10..=500).
    pub history_cap: Option<usize>,
    /// Open on the home mix (likes + trending + fresh finds) at launch.
    pub home_on_launch: Option<bool>,
    /// How many results a `search` fetches (10..=50).
    pub search_limit: Option<usize>,
    /// Mouse reporting in the interactive UI (clicks, wheel, hover). Off
    /// gives plain terminal text selection back.
    pub mouse: Option<bool>,
}

/// Optional API credentials. `client_id` is your own SoundCloud application
/// key (registering one requires an Artist Pro subscription); when set it
/// takes precedence over the discovered public web-player id.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    /// Built-in theme name (e.g. `nord`, `dracula`). Default `soundcloud`.
    pub name: Option<String>,
    /// Accent color override, `#RRGGBB`, applied on top of the theme.
    pub accent: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PlayerConfig {
    /// Initial volume in mpv units (100 = normal).
    pub volume: f64,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self { volume: 50.0 }
    }
}

impl Config {
    /// Load `~/.config/soundclied/config.toml`; missing or malformed files
    /// fall back to defaults.
    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    pub(crate) fn load_from(path: &std::path::Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        match Self::parse(&raw) {
            Some(config) => config,
            None => {
                eprintln!("warning: ignoring malformed {}", path.display());
                Self::default()
            }
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        toml::from_str(raw).ok()
    }

    /// Theme from the configured preset name plus any accent override. An
    /// unknown name warns and falls back to the default.
    pub fn theme(&self) -> Theme {
        if let Some(name) = self.theme.name.as_deref()
            && Theme::named(name).is_none()
        {
            eprintln!("warning: unknown theme {name:?} — using the default");
        }
        Theme::resolve(self.theme.name.as_deref(), self.theme.accent.as_deref())
    }
}

fn ensure_dir(dir: &std::path::Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// Read the cached client id, returning `None` when missing or empty.
pub fn read_client_id() -> Option<String> {
    read_client_id_at(&client_id_path())
}

/// The user's own API client id from `config.toml` (`[api] client_id`),
/// trimmed; `None` when unset or empty.
pub fn read_api_client_id() -> Option<String> {
    Config::load()
        .api
        .client_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// Read the config as a TOML tree, let `f` mutate it, and write it back. Missing
/// or malformed files start from an empty table.
fn update_config(f: impl FnMut(&mut toml::map::Map<String, toml::Value>)) -> io::Result<()> {
    update_config_at(&config_path(), f)
}

fn update_config_at(
    path: &std::path::Path,
    mut f: impl FnMut(&mut toml::map::Map<String, toml::Value>),
) -> io::Result<()> {
    // `toml::Value`'s FromStr parses a single value, not a document — use
    // `toml::from_str` so existing tables (settings, theme, …) are preserved.
    let mut root: toml::Value = fs::read_to_string(path)
        .ok()
        .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
    let table = root.as_table_mut().expect("config root is a table");
    f(table);
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let serialized = toml::to_string_pretty(&root).map_err(io::Error::other)?;
    fs::write(path, serialized)
}

/// Persist one `/settings` toggle under `[settings]`, preserving everything else.
pub fn write_setting(key: &str, value: bool) -> io::Result<()> {
    update_config(|table| {
        let settings = table
            .entry("settings".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(settings) = settings.as_table_mut() {
            settings.insert(key.to_string(), toml::Value::Boolean(value));
        }
    })
}

/// Persist one `/settings` numeric value under `[settings]`, preserving the rest.
pub fn write_setting_usize(key: &str, value: usize) -> io::Result<()> {
    update_config(|table| {
        let settings = table
            .entry("settings".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(settings) = settings.as_table_mut() {
            settings.insert(key.to_string(), toml::Value::Integer(value as i64));
        }
    })
}

/// Persist the startup volume under `[player]`, preserving everything else.
pub fn write_player_volume(volume: f64) -> io::Result<()> {
    update_config(|table| {
        let player = table
            .entry("player".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(player) = player.as_table_mut() {
            player.insert("volume".to_string(), toml::Value::Float(volume));
        }
    })
}

/// Persist the chosen theme preset under `[theme] name`.
pub fn write_theme_name(name: &str) -> io::Result<()> {
    update_config(|table| {
        let theme = table
            .entry("theme".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(theme) = theme.as_table_mut() {
            theme.insert("name".to_string(), toml::Value::String(name.to_string()));
        }
    })
}

/// Write the client id with mode 0600 so other users can't read it.
pub fn write_client_id(id: &str) -> io::Result<()> {
    write_client_id_at(&client_id_path(), id)
}

pub(crate) fn read_client_id_at(path: &std::path::Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(crate) fn write_client_id_at(path: &std::path::Path, id: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    // `mode` above only applies when the file is created. A cache seeded by an
    // older build (or by hand) must still end up 0600 after a refresh.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(id.trim().as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soundclied-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn client_id_roundtrip() {
        let path = temp_file("client_id");
        assert!(read_client_id_at(&path).is_none());
        write_client_id_at(&path, "  abc123  ").unwrap();
        assert_eq!(read_client_id_at(&path).as_deref(), Some("abc123"));

        // SoundCloud rotates the id; a refresh must replace the stale value.
        write_client_id_at(&path, "fresh456").unwrap();
        assert_eq!(read_client_id_at(&path).as_deref(), Some("fresh456"));

        // A pre-existing, looser file must be tightened on refresh too.
        let existing = temp_file("client_id_existing");
        std::fs::write(&existing, "stale").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_client_id_at(&existing, "fresh789").unwrap();
        assert_eq!(read_client_id_at(&existing).as_deref(), Some("fresh789"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "refresh must not keep a world-readable cache");
        }
        let _ = std::fs::remove_file(&existing);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "client id cache must be 0600");
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_file_is_none() {
        let path = temp_file("empty_client_id");
        std::fs::write(&path, "   \n").unwrap();
        assert!(read_client_id_at(&path).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn config_parses_api_client_id() {
        let config = Config::parse("[api]\nclient_id = \"my-pro-key\"\n").unwrap();
        assert_eq!(config.api.client_id.as_deref(), Some("my-pro-key"));
        // Existing configs without [api] keep working.
        let legacy = Config::parse("[player]\nvolume = 40\n").unwrap();
        assert!(legacy.api.client_id.is_none());
    }

    #[test]
    fn config_defaults_to_orange() {
        let config = Config::default();
        assert_eq!(config.theme().accent, crate::theme::SOUNDCLOUD_ORANGE);
        assert_eq!(config.player.volume, 50.0);
    }

    #[test]
    fn config_parses_accent_and_volume() {
        let config =
            Config::parse("[theme]\naccent = \"#00FF00\"\n[player]\nvolume = 33.0\n").unwrap();
        assert_eq!(config.theme().accent, crate::theme::Rgb::new(0, 255, 0));
        assert_eq!(config.player.volume, 33.0);
    }

    #[test]
    fn config_theme_name_selects_preset() {
        let config = Config::parse("[theme]\nname = \"nord\"\n").unwrap();
        let theme = config.theme();
        assert_eq!(theme.name, "nord");
        assert_eq!(
            theme.accent,
            crate::theme::Theme::named("nord").unwrap().accent
        );
    }

    #[test]
    fn config_theme_name_with_accent_override() {
        let config = Config::parse("[theme]\nname = \"nord\"\naccent = \"#FF0000\"\n").unwrap();
        let theme = config.theme();
        assert_eq!(theme.name, "nord");
        assert_eq!(theme.accent, crate::theme::Rgb::new(255, 0, 0));
    }

    #[test]
    fn config_unknown_theme_name_falls_back() {
        let config = Config::parse("[theme]\nname = \"bogus\"\n").unwrap();
        assert_eq!(config.theme().name, "soundcloud");
    }

    #[test]
    fn malformed_config_falls_back() {
        assert!(Config::parse("this is not toml =").is_none());
        let path = temp_file("bad_config.toml");
        std::fs::write(&path, "not = toml =").unwrap();
        let config = Config::load_from(&path);
        assert_eq!(config.theme().accent, crate::theme::SOUNDCLOUD_ORANGE);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn separate_writes_preserve_each_other() {
        let path = temp_file("two_writes.toml");
        let _ = std::fs::remove_file(&path);
        update_config_at(&path, |table| {
            table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("player_bar".into(), toml::Value::Boolean(false));
        })
        .unwrap();
        update_config_at(&path, |table| {
            table
                .entry("theme".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("name".into(), toml::Value::String("nord".into()));
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let config = Config::parse(&raw).unwrap();
        assert_eq!(
            config.settings.player_bar,
            Some(false),
            "settings survived the theme write: {raw}"
        );
        assert_eq!(config.theme().name, "nord");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn settings_and_theme_roundtrip_through_toml() {
        let path = temp_file("settings.toml");
        let _ = std::fs::remove_file(&path);
        update_config_at(&path, |table| {
            let settings = table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            settings
                .as_table_mut()
                .unwrap()
                .insert("shimmer".into(), toml::Value::Boolean(false));
            let theme = table
                .entry("theme".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            theme
                .as_table_mut()
                .unwrap()
                .insert("name".into(), toml::Value::String("nord".into()));
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let config = Config::parse(&raw).unwrap();
        assert_eq!(config.settings.shimmer, Some(false));
        assert_eq!(config.settings.player_bar, None, "unset stays None");
        assert_eq!(config.theme().name, "nord");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn config_parses_cover_art_and_radio_settings() {
        let raw = "[settings]\ncover_art = false\nradio = true\n";
        let config = Config::parse(raw).unwrap();
        assert_eq!(config.settings.cover_art, Some(false));
        assert_eq!(config.settings.radio, Some(true));
        // Legacy configs without the new keys keep working (None = default on).
        let legacy = Config::parse("[settings]\nshimmer = false\n").unwrap();
        assert_eq!(legacy.settings.cover_art, None);
        assert_eq!(legacy.settings.radio, None);
    }

    #[test]
    fn config_parses_history_cap() {
        let config = Config::parse("[settings]\nhistory_cap = 100\n").unwrap();
        assert_eq!(config.settings.history_cap, Some(100));
        // Legacy configs without the key keep the default (None).
        let legacy = Config::parse("[settings]\nshimmer = true\n").unwrap();
        assert_eq!(legacy.settings.history_cap, None);
    }

    #[test]
    fn player_volume_persists_and_preserves_settings() {
        let path = temp_file("player_volume.toml");
        let _ = std::fs::remove_file(&path);
        // A settings toggle first…
        update_config_at(&path, |table| {
            table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("shimmer".into(), toml::Value::Boolean(false));
        })
        .unwrap();
        // …then a volume write from the panel must keep it.
        update_config_at(&path, |table| {
            table
                .entry("player".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("volume".into(), toml::Value::Float(75.0));
        })
        .unwrap();
        let config = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.player.volume, 75.0);
        assert_eq!(config.settings.shimmer, Some(false));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn config_parses_search_limit() {
        let config = Config::parse("[settings]\nsearch_limit = 40\n").unwrap();
        assert_eq!(config.settings.search_limit, Some(40));
        let legacy = Config::parse("[settings]\nshimmer = true\n").unwrap();
        assert_eq!(legacy.settings.search_limit, None);
    }

    #[test]
    fn config_parses_home_on_launch() {
        let config = Config::parse("[settings]\nhome_on_launch = false\n").unwrap();
        assert_eq!(config.settings.home_on_launch, Some(false));
        // Legacy configs without the key keep the default (on).
        let legacy = Config::parse("[settings]\nshimmer = true\n").unwrap();
        assert_eq!(legacy.settings.home_on_launch, None);
    }

    #[test]
    fn history_cap_persists_alongside_toggles() {
        let path = temp_file("history_cap.toml");
        let _ = std::fs::remove_file(&path);
        // A toggle flip must not clobber the saved cap, and vice versa.
        update_config_at(&path, |table| {
            table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("history_cap".into(), toml::Value::Integer(250));
        })
        .unwrap();
        update_config_at(&path, |table| {
            table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("cover_art".into(), toml::Value::Boolean(false));
        })
        .unwrap();
        let config = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.settings.history_cap, Some(250));
        assert_eq!(config.settings.cover_art, Some(false));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cover_art_and_radio_persist_and_roundtrip() {
        let path = temp_file("new_settings.toml");
        let _ = std::fs::remove_file(&path);
        // Simulate the settings page flipping both new toggles.
        update_config_at(&path, |table| {
            let settings = table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            let settings = settings.as_table_mut().unwrap();
            settings.insert("cover_art".into(), toml::Value::Boolean(false));
            settings.insert("radio".into(), toml::Value::Boolean(false));
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let config = Config::parse(&raw).unwrap();
        assert_eq!(config.settings.cover_art, Some(false));
        assert_eq!(config.settings.radio, Some(false));
        // Existing toggles survive alongside the new keys.
        update_config_at(&path, |table| {
            table
                .entry("settings".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .unwrap()
                .insert("shimmer".into(), toml::Value::Boolean(false));
        })
        .unwrap();
        let config = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.settings.shimmer, Some(false));
        assert_eq!(config.settings.cover_art, Some(false));
        let _ = std::fs::remove_file(&path);
    }
}
