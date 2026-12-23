//! `scl` interactive shell — the CLI front end.
//!
//! Line-based, no alternate screen: every command prints normal terminal
//! output, so scrollback, pipes and copy-paste keep working. Playback runs in
//! the existing background task (mpv for clear tracks, FairPlay on macOS for
//! DRM-gated ones).

use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::time::Duration;

use color_eyre::eyre::{Result, eyre};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

use crate::adblock::{self, Playability, SkipReason};
use crate::api::{
    Client, Comment, LikedItem, Playlist, Resolved, SearchCollection, SearchFilters, SearchItem,
    Selection, SelectionItem, SystemPlaylist, Track, User,
};
use crate::art;
use crate::auth::{self, AuthToken};
use crate::auth_flow;
use crate::playback::{PlaybackCmd, PlaybackHandle, PlayerSnapshot, RepeatMode};
use crate::rng::Rng;
use crate::theme::{PRESETS, Theme};
use crate::tui;

mod ui;

/// Panel / marker glyphs — the Claude-style sparkle family (all single-column).
const ICON_LIKES: &str = "✷";
const ICON_TRENDING: &str = "✶";
const ICON_SEARCH: &str = "✻";
const ICON_STREAM: &str = "✧";
const ICON_RECENT: &str = "↺";
const BULLET: &str = "·";

/// What to do after the banner, before reading commands.
pub enum Initial {
    None,
    Query(String),
    Track(Box<Track>),
    Command(String),
}

/// Per-section network budget on the home page. Sections load in parallel,
/// so one slow endpoint never holds up the rest of the landing.
const SECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Search seeds for the shuffled "fresh finds" section. api-v2 no longer
/// serves genre-scoped charts (they answer `{}`), so variety comes from a
/// randomly picked seed plus offset, with the results shuffled — a different
/// corner of SoundCloud every launch, and again on every `home`.
pub(crate) const FRESH_SEEDS: [&str; 20] = [
    "lo-fi beats",
    "deep house",
    "techno",
    "ambient",
    "jazz",
    "hip hop",
    "drum and bass",
    "synthwave",
    "phonk",
    "afrobeats",
    "indie",
    "soul",
    "funk",
    "trance",
    "dubstep",
    "uk garage",
    "shoegaze",
    "bossa nova",
    "breakcore",
    "post-punk",
];

#[derive(Debug, Clone)]
struct Entry {
    track: Track,
    skip: Option<SkipReason>,
}

#[derive(Debug, Clone)]
struct TrackRow {
    track: Track,
    skip: Option<SkipReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListKind {
    None,
    Tracks,
    Playlists,
    /// Unified search: `self.entries` are tracks, `self.playlists` are
    /// playlists/albums, and both `play <n>` and `open <n>` are valid.
    Mixed,
}

/// What a `next_href` cursor will produce when followed by `more`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageKind {
    Tracks,
    Likes,
    Playlists,
    Users,
    Albums,
}

/// A saved cursor for the `more` command.
#[derive(Debug, Clone)]
struct NextPage {
    href: String,
    kind: PageKind,
}

/// One fetched cursor page, typed by what the cursor produces.
enum Fetched {
    Tracks(SearchCollection<Track>),
    Likes(SearchCollection<LikedItem>),
    Playlists(SearchCollection<Playlist>),
    Users(SearchCollection<User>),
    Albums(SearchCollection<Playlist>),
}

enum Control {
    Continue,
    Quit,
}

struct Shell {
    client: Client,
    playback: PlaybackHandle,
    theme: Theme,
    auth: Option<AuthToken>,
    entries: Vec<Entry>,
    playlists: Vec<Playlist>,
    /// Genre sets from the current `explore`/`genres` fetch, addressed by
    /// `genre <n|name>`.
    system_playlists: Vec<SystemPlaylist>,
    /// The subset of `system_playlists` that are actual genre rows
    /// (`trending-by-genre`); personalized mixes/stations live only in
    /// `system_playlists`.
    genre_playlists: Vec<SystemPlaylist>,
    /// The last user list shown, kept so `more` can append a cursor page.
    users_cache: Vec<User>,
    /// Cursor for the current list, if the endpoint offers another page.
    next_page: Option<NextPage>,
    kind: ListKind,
    title: String,
    last_selected: Option<usize>,
    /// The palette, shared with the UI loop so `/theme` repaints everything.
    theme_shared: SharedTheme,
    /// Running the full-screen UI (a terminal on both ends).
    interactive: bool,
    /// The full-screen UI's state; `None` over a pipe, where output prints.
    ui: Option<ui::SharedUi>,
    /// User toggle for the always-on bottom player bar.
    player_enabled: Arc<AtomicBool>,
    /// Settings toggle: mouse reporting (clicks, wheel, hover).
    mouse_enabled: Arc<AtomicBool>,
    /// Cached likes: radio seeding and the prompt's local suggestions.
    likes_cache: Arc<std::sync::Mutex<Vec<Track>>>,
    /// Settings toggle: show the live likes+search suggestion picker.
    suggestions_enabled: Arc<AtomicBool>,
    /// Settings toggle: the pulsing glint on the progress line / headers.
    shimmer_enabled: Arc<AtomicBool>,
    /// Settings toggle: fetch and render cover art / avatars.
    cover_art_enabled: Arc<AtomicBool>,
    /// Settings toggle: an active `/play` radio keeps extending itself.
    radio_enabled: Arc<AtomicBool>,
    /// Settings value: how many recently-played tracks to keep.
    history_cap: Arc<AtomicUsize>,
    /// Settings value: the startup volume (also applied live in the panel).
    startup_volume: Arc<AtomicUsize>,
    /// Settings toggle: open on the home mix at launch.
    home_enabled: Arc<AtomicBool>,
    /// Settings value: how many results a `search` fetches.
    search_limit: Arc<AtomicUsize>,
    /// Active `/play <song>` radio (seed + known ids) for auto-extend.
    radio: SharedRadio,
}

/// A running radio: the seed track and every id already queued.
struct RadioState {
    seed: Track,
    ids: std::collections::HashSet<u64>,
}
type SharedRadio = Arc<std::sync::Mutex<Option<RadioState>>>;
/// The palette shared with the long-lived background tasks (player bar,
/// banner shimmer) so a theme change repaints them too.
type SharedTheme = Arc<std::sync::Mutex<Theme>>;

/// Run the interactive shell.
pub async fn run(
    client: Client,
    playback: PlaybackHandle,
    theme: Theme,
    initial: Initial,
) -> Result<()> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let auth = auth::read_auth();
    let config = crate::config::Config::load();
    let saved = config.settings;
    let flag = |value: Option<bool>| Arc::new(AtomicBool::new(value.unwrap_or(true)));
    let history_cap = Arc::new(AtomicUsize::new(sanitize_history_cap(saved.history_cap)));
    let search_limit = Arc::new(AtomicUsize::new(sanitize_value(
        &SEARCH_LIMIT_SPEC,
        saved.search_limit,
    )));
    let startup_volume = Arc::new(AtomicUsize::new(sanitize_value(
        &VOLUME_SPEC,
        Some(config.player.volume.round() as usize),
    )));
    let radio: SharedRadio = Arc::new(std::sync::Mutex::new(None));
    let mut shell = Shell {
        client,
        playback,
        theme,
        auth,
        entries: Vec::new(),
        playlists: Vec::new(),
        system_playlists: Vec::new(),
        genre_playlists: Vec::new(),
        users_cache: Vec::new(),
        next_page: None,
        kind: ListKind::None,
        title: String::new(),
        last_selected: None,
        theme_shared: Arc::new(std::sync::Mutex::new(theme)),
        interactive,
        ui: interactive.then(|| Arc::new(std::sync::Mutex::new(ui::UiState::default()))),
        player_enabled: flag(saved.player_bar),
        mouse_enabled: flag(saved.mouse),
        likes_cache: Arc::new(std::sync::Mutex::new(Vec::new())),
        suggestions_enabled: flag(saved.suggestions),
        shimmer_enabled: flag(saved.shimmer),
        cover_art_enabled: flag(saved.cover_art),
        radio_enabled: flag(saved.radio),
        history_cap: Arc::clone(&history_cap),
        startup_volume,
        home_enabled: flag(saved.home_on_launch),
        search_limit,
        radio: Arc::clone(&radio),
    };
    let radio_task = spawn_radio_monitor(
        shell.playback.clone(),
        shell.client.clone(),
        radio,
        Arc::clone(&shell.radio_enabled),
    );
    let saver = spawn_session_saver(shell.playback.clone(), Arc::clone(&shell.history_cap));

    let result = if shell.interactive {
        ui::run_interactive(&mut shell, initial).await
    } else {
        match initial {
            Initial::None => {}
            Initial::Query(query) => shell.search(&query).await?,
            Initial::Track(track) => shell.play_track(*track).await?,
            Initial::Command(command) => {
                let _ = shell.dispatch(&command).await?;
            }
        }
        shell.command_loop().await
    };
    saver.abort();
    radio_task.abort();
    // Final save so the exact position at exit is captured.
    let snapshot = shell.playback.snapshot();
    if !snapshot.queue.is_empty() {
        let history = crate::session::load()
            .map(|s| s.history)
            .unwrap_or_default();
        let _ = crate::session::save(&crate::session::from_snapshot(&snapshot, history));
    }
    result
}

/// Periodically persist the queue/position/modes and record newly played
/// tracks in the history. Runs until aborted when the shell exits.
fn spawn_session_saver(
    playback: PlaybackHandle,
    history_cap: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut history = crate::session::load()
            .map(|s| s.history)
            .unwrap_or_default();
        let mut last_track: Option<u64> = None;
        let mut ticker = tokio::time::interval(Duration::from_secs(3));
        loop {
            ticker.tick().await;
            let snapshot = playback.snapshot();
            let cap = history_cap.load(Ordering::Relaxed);
            if let Some(track) = &snapshot.now_playing
                && last_track != Some(track.id)
            {
                crate::session::push_history_capped(&mut history, track, cap);
                last_track = Some(track.id);
            }
            // A smaller cap trims the saved history within one save cycle,
            // even when nothing new is playing.
            history.truncate(cap);
            // Don't clobber a saved session with an empty one.
            if !snapshot.queue.is_empty() {
                let session = crate::session::from_snapshot(&snapshot, history.clone());
                let _ = crate::session::save(&session);
            }
        }
    })
}

/// One numeric settings row: where it persists, its range, step, and the
/// presets Enter cycles through.
pub(crate) struct ValueSpec {
    /// Config key (used by the `persist` writer and to spot the volume row).
    pub(crate) key: &'static str,
    /// Smallest allowed value.
    pub(crate) min: usize,
    /// Largest allowed value.
    pub(crate) max: usize,
    /// The default when unset or out of range.
    pub(crate) default: usize,
    /// How much ←/→ moves by.
    pub(crate) step: usize,
    /// The presets Enter cycles through.
    pub(crate) presets: &'static [usize],
    /// Persist one change (called on every edit).
    pub(crate) persist: fn(usize) -> std::io::Result<()>,
}

/// `[settings] history_cap`: remembered recently-played tracks.
const HISTORY_CAP_SPEC: ValueSpec = ValueSpec {
    key: "history_cap",
    min: 10,
    max: 500,
    default: crate::session::HISTORY_CAP,
    step: 5,
    presets: &[10, 25, 50, 100, 250, 500],
    persist: |v| crate::config::write_setting_usize("history_cap", v),
};

/// `[player] volume`: the startup volume, also applied to the running
/// player when changed in the panel.
const VOLUME_SPEC: ValueSpec = ValueSpec {
    key: "volume",
    min: 0,
    max: 130,
    default: 50,
    step: 5,
    presets: &[25, 50, 75, 100],
    persist: |v| crate::config::write_player_volume(v as f64),
};

/// `[settings] search_limit`: results per `search` (one-shot and in-app).
const SEARCH_LIMIT_SPEC: ValueSpec = ValueSpec {
    key: "search_limit",
    min: 10,
    max: 50,
    default: 25,
    step: 5,
    presets: &[10, 25, 40, 50],
    persist: |v| crate::config::write_setting_usize("search_limit", v),
};

/// Clamp a loaded value into the spec's range, falling back to the first
/// preset when unset or out of range.
pub(crate) fn sanitize_value(spec: &ValueSpec, raw: Option<usize>) -> usize {
    match raw {
        Some(v) if (spec.min..=spec.max).contains(&v) => v,
        _ => spec.default,
    }
}

/// The `[settings] history_cap` as loaded.
fn sanitize_history_cap(raw: Option<usize>) -> usize {
    sanitize_value(&HISTORY_CAP_SPEC, raw)
}

/// Step a value by `delta` × step, clamped to the spec's range.
fn step_value(spec: &ValueSpec, current: usize, delta: i64) -> usize {
    let stepped = current as i64 + delta * spec.step as i64;
    stepped.clamp(spec.min as i64, spec.max as i64) as usize
}

/// The next preset for Enter: the nearest preset strictly above the current
/// value, wrapping back to the smallest from the largest.
fn next_preset(spec: &ValueSpec, current: usize) -> usize {
    match spec.presets.iter().position(|&p| p > current) {
        Some(i) => spec.presets[i],
        None => spec.presets[0],
    }
}

/// One-shot search used by `scl search <query>`.
pub async fn search_once(client: &Client, theme: &Theme, query: &str) -> Result<()> {
    if query.trim().is_empty() {
        return Err(eyre!("what should I search for?  e.g. scl search nujabes"));
    }
    let limit = sanitize_value(
        &SEARCH_LIMIT_SPEC,
        crate::config::Config::load().settings.search_limit,
    );
    let mut spinner = Spinner::start(theme, "searching SoundCloud");
    let result = client.search_tracks(query, limit as u32).await;
    spinner.stop();
    let results = result?;
    let rows: Vec<TrackRow> = classify_entries(results.collection)
        .into_iter()
        .map(|entry| TrackRow {
            track: entry.track,
            skip: entry.skip,
        })
        .collect();
    print!(
        "{}",
        track_table(theme, &format!("tracks for “{query}”"), &rows, None)
    );
    Ok(())
}

/// Resolve `id`, URL or permalink to a track (used by `scl play`).
pub async fn resolve_track(client: &Client, arg: &str) -> Result<Track> {
    let arg = arg.trim();
    if arg.starts_with("http") {
        match client.resolve_url(arg).await? {
            Resolved::Track(track) => Ok(track),
            other => Err(eyre!("that URL is not a track: {other:?}")),
        }
    } else if let Ok(id) = arg.parse::<u64>() {
        Ok(client.track(id).await?)
    } else {
        Err(eyre!("not a track number, id, or URL"))
    }
}

impl Shell {
    /// The line-based loop used over a pipe: read a command per line, print
    /// its output, repeat until EOF or `quit`.
    async fn command_loop(&mut self) -> Result<()> {
        loop {
            let line = tokio::task::spawn_blocking(|| {
                let mut buffer = String::new();
                match io::stdin().read_line(&mut buffer) {
                    Ok(0) => Ok(None),
                    Ok(_) => Ok(Some(buffer)),
                    Err(err) => Err(err),
                }
            })
            .await??;

            let Some(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                self.print_status();
                continue;
            }

            let result = self.dispatch(line).await;
            self.check_session();
            match result {
                Ok(Control::Quit) => break,
                Ok(Control::Continue) => {}
                Err(err) => self.error(&err.to_string()),
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------- output

    /// Write output: into the view below the tab bar in the UI, `print!` over a pipe.
    /// A trailing newline ends the block (as with `print!`).
    fn emit(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.ui_push(ui::Item::text(text)) {
            print!("{}", tui::strip_hits(text));
            let _ = io::stdout().flush();
        }
    }

    /// `println!` for the transcript.
    fn emitln(&self, line: &str) {
        if !self.ui_push(ui::Item::text(line)) {
            println!("{}", tui::strip_hits(line));
        }
    }

    /// One line that runs `action` when clicked (plain text over a pipe).
    fn emit_click(&self, line: &str, action: ui::Action) {
        if !self.ui_push(ui::Item::clickable(line, action)) {
            println!("{}", tui::strip_hits(line));
        }
    }

    /// A spinner above the prompt until the guard drops (no-op over a pipe).
    fn spinner(&self, label: &str) -> ui::Busy {
        ui::Busy::start(self.ui.as_ref(), label)
    }

    /// The likes cache, cloned (it is shared with the prompt's suggestions).
    fn liked_tracks(&self) -> Vec<Track> {
        self.likes_cache
            .lock()
            .map(|likes| likes.clone())
            .unwrap_or_default()
    }

    fn set_likes(&self, tracks: Vec<Track>) {
        if let Ok(mut likes) = self.likes_cache.lock() {
            *likes = tracks;
        }
    }

    /// `player` toggles the always-on bottom bar; `player on|off` sets it.
    fn player_cmd(&mut self, arg: &str) {
        let enable = match arg.trim().to_lowercase().as_str() {
            "" => !self.player_enabled.load(Ordering::Relaxed),
            "on" => true,
            "off" => false,
            _ => {
                self.error("usage: player [on|off]");
                return;
            }
        };
        self.player_enabled.store(enable, Ordering::Relaxed);
        let _ = crate::config::write_setting("player_bar", enable);
        self.success(if enable {
            "bottom player on"
        } else {
            "bottom player off"
        });
    }

    async fn dispatch(&mut self, line: &str) -> Result<Control> {
        // `@user likes` / `@user followers` / `@user` → normal commands.
        let rewritten;
        let line = match at_command(line) {
            Some(command) => {
                rewritten = command;
                rewritten.as_str()
            }
            None => line,
        };
        // A leading `/` is optional: `/history` == `history` (both modes).
        let unslashed;
        let line = match line.trim().strip_prefix('/') {
            Some(rest) => {
                unslashed = rest.trim().to_string();
                unslashed.as_str()
            }
            None => line,
        };
        let (command, rest) = split_command(line);
        let command = command.to_lowercase();
        // Track the open tab in the pinned tab bar for any view opened from
        // the prompt (aliases like `l` / `fresh` included).
        if self.ui.is_some() {
            let tab = match command.as_str() {
                "home" => "home",
                "likes" | "l" if rest.trim().is_empty() => "likes",
                "trending" | "fresh" | "charts" => "trending",
                "explore" | "browse" | "discover" => "explore",
                "help" | "?" | "h" => "help",
                _ => "",
            };
            if !tab.is_empty()
                && let Some(ui) = &self.ui
            {
                ui::set_active_tab(ui, tab);
            }
        }
        match command.as_str() {
            "help" | "?" | "h" => self.help(),
            "quit" | "exit" | "q" => return Ok(Control::Quit),
            "home" => self.home().await?,
            "search" | "s" => self.search(rest).await?,
            "find" => self.find(rest).await?,
            "likes" | "l" => {
                if rest.trim().is_empty() {
                    self.likes().await?;
                } else {
                    self.user_likes_page(rest).await?;
                }
            }
            "followers" => self.followers_page(rest, false).await?,
            "following" | "followings" => self.followers_page(rest, true).await?,
            "tracks" => self.user_tracks_page(rest).await?,
            "top" => self.user_toptracks_page(rest).await?,
            "info" | "track" => self.info_page(rest)?,
            "comments" => self.comments_page().await?,
            "likers" => self.likers_page().await?,
            "suggest" => self.suggest(rest).await?,
            "trending" | "fresh" | "charts" => self.discover().await?,
            "explore" | "browse" | "discover" => self.explore().await?,
            "stream" | "feed" => self.stream().await?,
            "genres" | "genre" => self.genre_cmd(rest).await?,
            "mix" | "station" | "stations" => self.mix_cmd(rest).await?,
            "appears" | "appearsin" => self.appears_page().await?,
            "reposters" => self.reposters_page().await?,
            "albums" => self.user_albums_page(rest).await?,
            "spotlight" | "pinned" => self.user_spotlight_page(rest).await?,
            "playlists" | "pl" => self.playlists_page().await?,
            "open" => self.open(rest).await?,
            "more" | "nextpage" => self.more().await?,
            "play" | "p" => self.play(rest).await?,
            "force" | "f" => self.force(rest).await?,
            "pause" => self.pause().await?,
            "resume" | "r" => self.resume().await?,
            "toggle" => self.toggle().await?,
            "next" | "n" | "skip" => self.next().await?,
            "prev" | "previous" | "back" => self.prev().await?,
            "shuffle" => self.shuffle_cmd(rest),
            "repeat" => self.repeat_cmd(rest),
            "playnext" | "pn" => self.playnext(rest).await?,
            "enqueue" | "eq" => self.enqueue(rest).await?,
            "seek" => self.seek(rest).await?,
            "vol" | "volume" => self.volume(rest).await?,
            "queue" => self.queue_page().await?,
            "now" | "np" | "status" => self.print_status(),
            "live" | "viz" | "playing" => self.live().await?,
            "cover" | "art" => self.cover().await?,
            "restore" | "continue" => self.restore().await?,
            "history" | "recent" | "recentlyplayed" | "recently" => {
                let sub = rest.trim().to_lowercase();
                if matches!(sub.as_str(), "clear" | "reset" | "-c" | "--clear") {
                    self.clear_history();
                } else {
                    self.history_page().await?;
                }
            }
            "clearhistory" => self.clear_history(),
            "profile" | "whois" => self.profile_page(rest).await?,
            "alt" | "a" => self.alternates().await?,
            "web" | "o" => self.open_web()?,
            "like" | "unlike" => self.like_cmd()?,
            "login" => self.login().await?,
            "logout" => self.logout()?,
            "whoami" => self.whoami().await?,
            "account" | "tier" | "plan" => self.account(),
            "player" => self.player_cmd(rest),
            "theme" => self.theme_cmd(rest)?,
            "settings" | "setting" => self.settings_page().await?,
            "themes" => self.themes_page().await?,
            "clear" | "cls" => match &self.ui {
                Some(ui) => ui::clear(ui),
                None => {
                    print!("\x1b[2J\x1b[H");
                    io::stdout().flush()?;
                }
            },
            other => self.unknown(other),
        }
        Ok(Control::Continue)
    }

    /// `help`: the command list; in the UI each row puts its command into
    /// the prompt when clicked.
    fn help(&self) {
        let (text, inserts) = help_text_with_hits(&self.theme);
        if !self.ui_push(
            ui::Item::text(&text)
                .on_click(move |id| inserts.get(id as usize).cloned().map(ui::Action::Insert)),
        ) {
            print!("{}", tui::strip_hits(&text));
        }
    }

    fn clear_history(&self) {
        if let Some(mut session) = crate::session::load() {
            crate::session::clear_history(&mut session);
            self.success("play history cleared");
        } else {
            self.tip("no history to clear");
        }
    }

    /// `stream` — new tracks from the people you follow.
    async fn stream(&mut self) -> Result<()> {
        self.next_page = None;
        if !self.require_auth("the following feed") {
            return Ok(());
        }
        let limit = self.search_limit.load(Ordering::Relaxed) as u32;
        let mut spinner = self.spinner("loading your feed");
        let result = self.client.stream(limit.max(25)).await;
        spinner.stop();
        match result {
            Ok(tracks) => {
                self.entries = classify_entries(tracks);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = "new from people you follow".into();
                if self.entries.is_empty() {
                    self.tip("nothing new from the people you follow");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    // ------------------------------------------------------------ browsing

    async fn search(&mut self, query: &str) -> Result<()> {
        self.next_page = None;
        let query = query.trim();
        if query.is_empty() {
            self.error("what should I search for?  e.g. `search nujabes`");
            return Ok(());
        }

        let limit = self.search_limit.load(Ordering::Relaxed);
        let mut spinner = self.spinner("searching SoundCloud");
        let result = self.client.search_tracks(query, limit as u32).await;
        spinner.stop();

        match result {
            Ok(results) => {
                self.entries = classify_entries(results.collection);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = format!("tracks for “{query}”");
                self.print_entries();
                self.list_tip("`play <n>` to listen · `alt` for alternate uploads");
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// Track search with api-v2 filters (`genre:`, `duration:`, `license:`,
    /// `after:`, `sort:`). Falls back to the plain search when no filters
    /// were given.
    async fn search_with_filters(&mut self, query: &str, filters: SearchFilters) -> Result<()> {
        self.next_page = None;
        if filters.is_empty() {
            return self.search(query).await;
        }
        let limit = self.search_limit.load(Ordering::Relaxed) as u32;
        let mut spinner = self.spinner("searching SoundCloud");
        let result = self
            .client
            .search_tracks_filtered(query, limit, 0, &filters)
            .await;
        spinner.stop();

        match result {
            Ok(results) => {
                self.entries = classify_entries(results.collection);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = format!("tracks for “{query}”");
                if self.entries.is_empty() {
                    self.tip("nothing matched those filters — try fewer of them");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen · `alt` for alternate uploads");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// `/find [tracks|albums|playlists|users|all] <query>` — the API searches
    /// more than tracks; this surfaces albums, playlists and people too.
    /// Track searches accept `genre:`, `duration:`, `license:`, `after:` and
    /// `sort:` tokens.
    async fn find(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let arg = arg.trim();
        if arg.is_empty() {
            self.error(
                "usage: `find [tracks|albums|playlists|users|all] <query> \
                 [genre:… duration:… license:… after:… sort:…]`",
            );
            return Ok(());
        }
        let (kind, query) = match arg.split_once(' ') {
            Some((head, rest))
                if matches!(
                    head,
                    "tracks"
                        | "t"
                        | "playlists"
                        | "pl"
                        | "users"
                        | "people"
                        | "u"
                        | "albums"
                        | "album"
                        | "al"
                        | "all"
                ) =>
            {
                (head, rest.trim())
            }
            _ => ("tracks", arg),
        };
        if query.is_empty() {
            self.error("what should I search for?");
            return Ok(());
        }
        match kind {
            "playlists" | "pl" => {
                let mut spinner = self.spinner("searching playlists");
                let result = self.client.search_playlists(query, 30).await;
                spinner.stop();
                match result {
                    Ok(results) => {
                        let next = results.next_href;
                        self.playlists = results.collection;
                        self.kind = ListKind::Playlists;
                        self.title = format!("playlists for “{query}”");
                        self.next_page = next.map(|href| NextPage {
                            href,
                            kind: PageKind::Playlists,
                        });
                        if self.playlists.is_empty() {
                            self.tip("no playlists found");
                        } else {
                            self.print_playlists();
                            self.hint("`open <n>` to load a playlist");
                        }
                    }
                    Err(err) => self.error(&err.to_string()),
                }
            }
            "albums" | "album" | "al" => {
                let mut spinner = self.spinner("searching albums");
                let result = self.client.search_albums(query, 30).await;
                spinner.stop();
                match result {
                    Ok(results) => {
                        let next = results.next_href;
                        self.playlists = results.collection;
                        self.kind = ListKind::Playlists;
                        self.title = format!("albums for “{query}”");
                        self.next_page = next.map(|href| NextPage {
                            href,
                            kind: PageKind::Albums,
                        });
                        if self.playlists.is_empty() {
                            self.tip("no albums found");
                        } else {
                            self.print_playlists();
                            self.hint("`open <n>` to load an album");
                        }
                    }
                    Err(err) => self.error(&err.to_string()),
                }
            }
            "users" | "people" | "u" => {
                let mut spinner = self.spinner("searching people");
                let result = self.client.search_users(query, 30).await;
                spinner.stop();
                match result {
                    Ok(results) => {
                        if results.collection.is_empty() {
                            self.tip("no users found");
                        } else {
                            self.emitln(&self.theme.accent_bold(&format!(" people for “{query}”")));
                            for user in results.collection.iter().take(20) {
                                let mut line = format!("@{}", user.username);
                                if let Some(n) = user.followers_count {
                                    line.push_str(&format!("  · {n} followers"));
                                }
                                if let Some(n) = user.track_count {
                                    line.push_str(&format!("  · {n} tracks"));
                                }
                                let verified = if user.verified == Some(true) {
                                    " ✓"
                                } else {
                                    ""
                                };
                                self.emit_click(
                                    &format!(
                                        " {} {}{}",
                                        self.theme.dim("·"),
                                        self.theme.bold(&line),
                                        self.theme.ok(verified)
                                    ),
                                    ui::Action::Profile(user_handle(user)),
                                );
                            }
                        }
                    }
                    Err(err) => self.error(&err.to_string()),
                }
            }
            "all" => self.find_all(query).await?,
            _ => {
                let (query, filters) = match parse_search_filters(query) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        self.error(&err.to_string());
                        return Ok(());
                    }
                };
                if query.is_empty() {
                    self.error("what should I search for?");
                    return Ok(());
                }
                self.search_with_filters(&query, filters).await?;
            }
        }
        Ok(())
    }

    /// Unified `/search`: tracks, playlists and people in one ranked list.
    /// `play <n>` addresses the tracks, `open <n>` the playlists/albums.
    async fn find_all(&mut self, query: &str) -> Result<()> {
        self.next_page = None;
        let limit = self.search_limit.load(Ordering::Relaxed) as u32;
        let mut spinner = self.spinner("searching SoundCloud");
        let result = self.client.search_all(query, limit, 0).await;
        spinner.stop();
        let results = match result {
            Ok(results) => results,
            Err(err) => {
                self.error(&err.to_string());
                return Ok(());
            }
        };

        let mut tracks = Vec::new();
        let mut playlists = Vec::new();
        let mut users = Vec::new();
        for item in results.collection {
            match item {
                SearchItem::Track(track) => tracks.push(*track),
                SearchItem::Playlist(playlist) => playlists.push(*playlist),
                SearchItem::User(user) => users.push(*user),
                SearchItem::Other => {}
            }
        }

        self.entries = classify_entries(tracks);
        self.playlists = playlists;
        self.last_selected = None;
        self.kind = ListKind::Mixed;
        self.title = format!("top results for “{query}”");
        if !self.entries.is_empty() {
            self.print_entries();
        }
        if !self.playlists.is_empty() {
            self.emitln("");
            self.emit_playlists("playlists & albums", &self.playlists);
        }
        if !users.is_empty() {
            self.emitln("");
            self.emitln(&self.theme.accent_bold(&format!(" people for “{query}”")));
            for user in users.iter().take(10) {
                let mut line = format!("@{}", user.username);
                if let Some(n) = user.followers_count {
                    line.push_str(&format!("  · {n} followers"));
                }
                if user.verified == Some(true) {
                    line.push_str("  ✓");
                }
                self.emit_click(
                    &format!(" {} {}", self.theme.dim("·"), self.theme.bold(&line)),
                    ui::Action::Profile(user_handle(user)),
                );
            }
        }
        if self.entries.is_empty() && self.playlists.is_empty() && users.is_empty() {
            self.tip(&format!("nothing found for “{query}”"));
        } else {
            self.hint("`play <n>` for tracks · `open <n>` for playlists · `profile @user`");
        }
        Ok(())
    }

    /// `more` — follow the current list's cursor and append the next page.
    /// User uploads, followers, likes, albums, playlist search and the
    /// library are cursor based; this is the only way past page one.
    async fn more(&mut self) -> Result<()> {
        let Some(page) = self.next_page.take() else {
            self.tip("nothing more to load — this list is complete");
            return Ok(());
        };
        let mut spinner = self.spinner("loading more");
        let fetched = match page.kind {
            PageKind::Tracks => self
                .client
                .page::<Track>(&page.href)
                .await
                .map(Fetched::Tracks),
            PageKind::Likes => self
                .client
                .page::<LikedItem>(&page.href)
                .await
                .map(Fetched::Likes),
            PageKind::Playlists => self
                .client
                .page::<Playlist>(&page.href)
                .await
                .map(Fetched::Playlists),
            PageKind::Users => self
                .client
                .page::<User>(&page.href)
                .await
                .map(Fetched::Users),
            PageKind::Albums => self
                .client
                .page::<Playlist>(&page.href)
                .await
                .map(Fetched::Albums),
        };
        spinner.stop();

        let (next_href, added) = match fetched {
            Ok(Fetched::Tracks(collection)) => {
                let added = self.append_tracks(collection.collection);
                (collection.next_href, added)
            }
            Ok(Fetched::Likes(collection)) => {
                let tracks: Vec<Track> = collection
                    .collection
                    .into_iter()
                    .filter_map(LikedItem::into_track)
                    .collect();
                let added = self.append_tracks(tracks);
                (collection.next_href, added)
            }
            Ok(Fetched::Playlists(collection)) | Ok(Fetched::Albums(collection)) => {
                let added = self.append_playlists(collection.collection);
                (collection.next_href, added)
            }
            Ok(Fetched::Users(collection)) => {
                let added = self.append_users(collection.collection);
                (collection.next_href, added)
            }
            Err(err) => {
                self.error(&err.to_string());
                return Ok(());
            }
        };
        self.next_page = next_href.map(|href| NextPage {
            href,
            kind: page.kind,
        });
        match page.kind {
            PageKind::Tracks | PageKind::Likes => {
                if self.entries.is_empty() {
                    self.tip("no more tracks");
                } else {
                    self.print_entries();
                }
            }
            PageKind::Playlists | PageKind::Albums => self.print_playlists(),
            PageKind::Users => {
                let title = self.title.clone();
                let users = self.users_cache.clone();
                self.users_page(&title, users).await?;
            }
        }
        if added == 0 {
            self.tip("no new entries on that page");
        }
        if self.next_page.is_none() {
            self.tip("that was the last page");
        }
        Ok(())
    }

    fn append_tracks(&mut self, tracks: Vec<Track>) -> usize {
        let mut seen: std::collections::HashSet<u64> =
            self.entries.iter().map(|entry| entry.track.id).collect();
        let before = self.entries.len();
        self.entries.extend(
            classify_entries(tracks)
                .into_iter()
                .filter(|entry| seen.insert(entry.track.id)),
        );
        self.entries.len() - before
    }

    fn append_playlists(&mut self, playlists: Vec<Playlist>) -> usize {
        let mut seen: std::collections::HashSet<u64> =
            self.playlists.iter().map(|playlist| playlist.id).collect();
        let before = self.playlists.len();
        self.playlists.extend(
            playlists
                .into_iter()
                .filter(|playlist| seen.insert(playlist.id)),
        );
        self.playlists.len() - before
    }

    fn append_users(&mut self, users: Vec<User>) -> usize {
        let mut seen: std::collections::HashSet<u64> =
            self.users_cache.iter().map(|user| user.id).collect();
        let before = self.users_cache.len();
        self.users_cache
            .extend(users.into_iter().filter(|user| seen.insert(user.id)));
        self.users_cache.len() - before
    }

    /// `explore` — SoundCloud's editorial home rows (`/mixed-selections`):
    /// artists to watch, curated playlists, editors' picks and genre rows.
    async fn explore(&mut self) -> Result<()> {
        self.next_page = None;
        let mut spinner = self.spinner("loading SoundCloud's home page");
        let result = self.client.mixed_selections().await;
        spinner.stop();
        let selections = match result {
            Ok(selections) => selections,
            Err(err) => {
                self.error(&err.to_string());
                return Ok(());
            }
        };

        self.playlists.clear();
        self.system_playlists.clear();
        self.genre_playlists.clear();
        let mut number = 0usize;
        let mut seen_users: std::collections::HashSet<String> = std::collections::HashSet::new();
        self.emitln(&self.theme.accent_bold(" explore — SoundCloud home"));
        const MAX_PER_SECTION: usize = 8;
        for selection in &selections {
            if selection.items.collection.is_empty() {
                continue;
            }
            self.emitln("");
            self.emitln(&self.theme.bold(&format!(" {}", selection.title)));
            if let Some(description) = selection
                .description
                .as_deref()
                .filter(|value| !value.is_empty())
            {
                self.emitln(&format!(" {}", self.theme.dim(description)));
            }
            let is_genres =
                selection.tracking_feature_name.as_deref() == Some("trending-by-genre-playlists");
            for item in selection.items.collection.iter().take(MAX_PER_SECTION) {
                match item {
                    SelectionItem::Playlist(playlist) => {
                        number += 1;
                        self.playlists.push((**playlist).clone());
                        let artist = playlist
                            .user
                            .as_ref()
                            .map(|user| user.username.as_str())
                            .unwrap_or("");
                        let count = playlist.track_count.unwrap_or(0);
                        self.emit_click(
                            &format!(
                                " {}  {}  {}",
                                self.theme.dim(&format!("{number:>2}")),
                                truncate(&playlist.title, 38),
                                self.theme.dim(&format!("{artist} · {count} tracks")),
                            ),
                            ui::Action::OpenPlaylist {
                                id: playlist.id,
                                title: playlist.title.clone(),
                            },
                        );
                    }
                    SelectionItem::SystemPlaylist(playlist) => {
                        self.system_playlists.push((**playlist).clone());
                        let index = self.system_playlists.len();
                        if is_genres {
                            self.genre_playlists.push((**playlist).clone());
                            // Genre rows are addressed by title: the number
                            // shown is the mix index, not the genre index.
                            self.emit_click(
                                &format!(
                                    " {}  {}  {}",
                                    self.theme.dim(&format!("{index:>2}")),
                                    truncate(&playlist.title, 38),
                                    self.theme
                                        .dim(&format!("genre — `genre {}`", playlist.title)),
                                ),
                                ui::Action::Run(format!("genre {}", playlist.title)),
                            );
                        } else {
                            self.emit_click(
                                &format!(
                                    " {}  {}  {}",
                                    self.theme.dim(&format!("{index:>2}")),
                                    truncate(&playlist.title, 38),
                                    self.theme.dim(&format!("mix — `mix {index}`")),
                                ),
                                ui::Action::Run(format!("mix {index}")),
                            );
                        }
                    }
                    SelectionItem::User(user) => {
                        if seen_users.insert(user.username.to_lowercase()) {
                            self.emit_click(
                                &format!(" {}  @{}", self.theme.dim(" ·"), user.username),
                                ui::Action::Profile(user_handle(user)),
                            );
                        }
                    }
                    SelectionItem::Other => {}
                }
            }
        }
        if self.playlists.is_empty() && self.system_playlists.is_empty() {
            self.tip("SoundCloud's home page returned nothing — try again later");
            return Ok(());
        }
        self.kind = ListKind::Playlists;
        self.title = "explore".into();
        self.hint("`open <n>` for playlists · `genres` · `mix <n|name>` for mixes");
        Ok(())
    }

    /// `genres` lists SoundCloud's trending-by-genre rows; `genre <n|name>`
    /// loads one as a playable track list. These rows replace the genre
    /// charts api-v2 no longer serves.
    async fn genre_cmd(&mut self, arg: &str) -> Result<()> {
        if self.genre_playlists.is_empty() {
            let mut spinner = self.spinner("loading genres");
            let result = self.client.mixed_selections().await;
            spinner.stop();
            match result {
                Ok(selections) => self.collect_system_playlists(&selections),
                Err(err) => {
                    self.error(&err.to_string());
                    return Ok(());
                }
            }
        }

        let arg = arg.trim();
        if arg.is_empty() {
            self.print_genres();
            return Ok(());
        }

        let chosen = if let Ok(number) = arg.parse::<usize>() {
            if number == 0 {
                self.error("genre entries are numbered from 1 — run `genres`");
                return Ok(());
            }
            self.genre_playlists
                .get(number - 1)
                .or_else(|| self.system_playlists.get(number - 1))
                .cloned()
        } else {
            self.find_system_playlist(arg)
        };
        let url = match chosen {
            Some(playlist) => system_playlist_url(&playlist),
            None => format!(
                "https://soundcloud.com/discover/sets/trending-by-genre:{}",
                arg.to_lowercase().replace(' ', "-")
            ),
        };
        self.play_system_playlist(url, "genre").await
    }

    /// `mix <n|name>` — open a personalized mix/station row (Your Mix, Daily
    /// Drops, Weekly Wave, artist stations) as a playable track list.
    async fn mix_cmd(&mut self, arg: &str) -> Result<()> {
        if self.system_playlists.is_empty() {
            let mut spinner = self.spinner("loading mixes");
            let result = self.client.mixed_selections().await;
            spinner.stop();
            match result {
                Ok(selections) => self.collect_system_playlists(&selections),
                Err(err) => {
                    self.error(&err.to_string());
                    return Ok(());
                }
            }
        }

        let arg = arg.trim();
        if arg.is_empty() {
            self.print_mixes();
            return Ok(());
        }
        let chosen = if let Ok(number) = arg.parse::<usize>() {
            if number == 0 {
                self.error("mix entries are numbered from 1 — run `mix`");
                return Ok(());
            }
            self.system_playlists.get(number - 1).cloned()
        } else {
            self.find_system_playlist(arg)
        };
        let Some(playlist) = chosen else {
            self.error(&format!("no mix “{arg}” — run `mix` to list them"));
            return Ok(());
        };
        self.play_system_playlist(system_playlist_url(&playlist), "mix")
            .await
    }

    /// Resolve a system playlist and hydrate its track stubs into playable
    /// tracks, then show them as the current list.
    async fn play_system_playlist(&mut self, url: String, label: &str) -> Result<()> {
        self.next_page = None;
        let mut spinner = self.spinner(&format!("loading {label} tracks"));
        let result = async {
            let playlist = self.client.system_playlist(&url).await?;
            let tracks = self.client.tracks_by_ids(&playlist.track_ids()).await?;
            Ok::<_, crate::api::ApiError>((playlist, tracks))
        }
        .await;
        spinner.stop();

        match result {
            Ok((playlist, tracks)) => {
                self.entries = classify_entries(tracks);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = format!("{} · {label}", playlist.title);
                if self.entries.is_empty() {
                    self.tip("that row is empty — try another");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen · `explore` for more");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// Find a system playlist by title or permalink suffix.
    fn find_system_playlist(&self, needle: &str) -> Option<SystemPlaylist> {
        self.system_playlists
            .iter()
            .find(|playlist| {
                playlist.title.eq_ignore_ascii_case(needle)
                    || playlist
                        .permalink
                        .as_deref()
                        .is_some_and(|permalink| permalink.eq_ignore_ascii_case(needle))
            })
            .cloned()
    }

    /// Pull system playlists out of an editorial response, keeping the genre
    /// subset separate for `genres`.
    fn collect_system_playlists(&mut self, selections: &[Selection]) {
        // Replace, not append: a re-fetch must not number rows twice.
        self.system_playlists.clear();
        self.genre_playlists.clear();
        for selection in selections {
            let is_genres =
                selection.tracking_feature_name.as_deref() == Some("trending-by-genre-playlists");
            for item in &selection.items.collection {
                if let SelectionItem::SystemPlaylist(playlist) = item {
                    self.system_playlists.push((**playlist).clone());
                    if is_genres {
                        self.genre_playlists.push((**playlist).clone());
                    }
                }
            }
        }
    }

    fn print_genres(&self) {
        if self.genre_playlists.is_empty() {
            self.tip("no genre rows came back — try again later");
            return;
        }
        self.emitln(&self.theme.accent_bold(" genres — `genre <n|name>`"));
        for (index, playlist) in self.genre_playlists.iter().enumerate() {
            let count = playlist.track_count.unwrap_or(playlist.tracks.len() as u64);
            self.emit_click(
                &format!(
                    " {}  {}  {}",
                    self.theme.dim(&format!("{:>2}", index + 1)),
                    truncate(&playlist.title, 28),
                    self.theme.dim(&format!("{count} tracks")),
                ),
                ui::Action::Run(format!("genre {}", index + 1)),
            );
        }
    }

    fn print_mixes(&self) {
        if self.system_playlists.is_empty() {
            self.tip("no mixes came back — try again later");
            return;
        }
        self.emitln(&self.theme.accent_bold(" mixes — `mix <n|name>`"));
        for (index, playlist) in self.system_playlists.iter().enumerate() {
            let count = playlist.track_count.unwrap_or(playlist.tracks.len() as u64);
            self.emit_click(
                &format!(
                    " {}  {}  {}",
                    self.theme.dim(&format!("{:>2}", index + 1)),
                    truncate(&playlist.title, 34),
                    self.theme.dim(&format!("{count} tracks")),
                ),
                ui::Action::Run(format!("mix {}", index + 1)),
            );
        }
    }

    /// `appears` — playlists and albums that contain the current track.
    async fn appears_page(&mut self) -> Result<()> {
        self.next_page = None;
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let mut spinner = self.spinner("looking for playlists");
        let result = self.client.track_playlists(track.id, 50, 0).await;
        spinner.stop();
        match result {
            Ok(playlists) => {
                self.playlists = playlists;
                self.kind = ListKind::Playlists;
                self.title = format!("playlists with “{}”", track.title);
                if self.playlists.is_empty() {
                    self.tip("no public playlists carry this track");
                } else {
                    self.print_playlists();
                    self.hint("`open <n>` to load a playlist");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// `reposters` — users who reposted the current track.
    async fn reposters_page(&mut self) -> Result<()> {
        self.next_page = None;
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let mut spinner = self.spinner("loading reposts");
        let result = self.client.track_reposters(track.id, 100).await;
        spinner.stop();
        match result {
            Ok(users) => {
                let title = format!("reposted by · {}", track.title);
                self.users_page(&title, users).await?;
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// `@user albums` — an artist's albums as an `open`-able playlist list.
    async fn user_albums_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let handle = arg.trim().trim_start_matches('@').to_string();
        let Some(user) = self.resolve_user(&handle).await else {
            self.error(&format!("no user “{handle}”"));
            return Ok(());
        };
        let mut spinner = self.spinner("loading albums");
        let result = self.client.user_albums_page(user.id, 100).await;
        spinner.stop();
        match result {
            Ok(collection) => {
                self.playlists = collection.collection;
                self.kind = ListKind::Playlists;
                self.title = format!("albums by @{}", user.username);
                self.next_page = collection.next_href.map(|href| NextPage {
                    href,
                    kind: PageKind::Albums,
                });
                if self.playlists.is_empty() {
                    self.tip("that artist has no albums");
                } else {
                    self.print_playlists();
                    self.hint("`open <n>` to load an album");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// `@user spotlight` — an artist's pinned tracks.
    async fn user_spotlight_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let handle = arg.trim().trim_start_matches('@').to_string();
        let Some(user) = self.resolve_user(&handle).await else {
            self.error(&format!("no user “{handle}”"));
            return Ok(());
        };
        let mut spinner = self.spinner("loading spotlight");
        let result = self.client.user_spotlight(user.id, 50).await;
        spinner.stop();
        match result {
            Ok(items) => {
                let mut tracks = Vec::new();
                let mut playlists = Vec::new();
                for item in items {
                    match item {
                        SearchItem::Track(track) => tracks.push(*track),
                        SearchItem::Playlist(playlist) => playlists.push(*playlist),
                        SearchItem::User(_) | SearchItem::Other => {}
                    }
                }
                self.entries = classify_entries(tracks);
                self.playlists = playlists;
                self.last_selected = None;
                self.kind = if self.playlists.is_empty() {
                    ListKind::Tracks
                } else {
                    ListKind::Mixed
                };
                self.title = format!("@{} spotlight", user.username);
                if self.entries.is_empty() && self.playlists.is_empty() {
                    self.tip("that artist has no spotlight items");
                } else {
                    if !self.entries.is_empty() {
                        self.print_entries();
                    }
                    if !self.playlists.is_empty() {
                        self.emitln("");
                        self.emit_playlists("pinned playlists", &self.playlists);
                    }
                    self.list_tip("`play <n>` for tracks · `open <n>` for playlists");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    async fn discover(&mut self) -> Result<()> {
        self.next_page = None;
        let mut spinner = self.spinner("loading trending tracks");
        let result = self.client.charts(25).await;
        spinner.stop();

        match result {
            Ok(tracks) => {
                self.entries = classify_entries(tracks);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = "trending on SoundCloud".into();
                if self.entries.is_empty() {
                    self.tip("nothing came back — `search <query>` to dig");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen · `search <query>` to dig");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    async fn likes(&mut self) -> Result<()> {
        self.next_page = None;
        if !self.require_auth("likes") {
            return Ok(());
        }

        let mut spinner = self.spinner("loading your likes");
        let result = self.client.me_likes(200, 0).await;
        spinner.stop();

        match result {
            Ok(tracks) => {
                self.entries = classify_entries(tracks);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = "your likes".into();
                if self.entries.is_empty() {
                    self.tip("no liked tracks (or the session expired — `login`)");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// The landing page: likes | trending on top, and a live search panel
    /// below whose starting suggestions are the shuffled fresh finds. Panels
    /// hold distinct songs and use dash bullets — `play <title words>` plays
    /// any of them and queues the mix.
    async fn home(&mut self) -> Result<()> {
        self.next_page = None;
        let authed = self.auth.is_some();
        let limit = search_rows_limit() as u32;
        let (seed, offset) = fresh_pick();

        let mut spinner = self.spinner("building your home mix");
        let client = &self.client;
        let (likes, trending, fresh, me, stream, recent) = tokio::join!(
            async {
                if authed {
                    bounded(client.me_likes(limit, 0)).await
                } else {
                    None
                }
            },
            bounded(client.charts(limit)),
            bounded(async {
                client
                    .search_tracks_from(seed, limit, offset)
                    .await
                    .map(|results| results.collection)
            }),
            async {
                if authed {
                    bounded(client.me()).await
                } else {
                    None
                }
            },
            async {
                if authed {
                    bounded(client.stream(limit)).await
                } else {
                    None
                }
            },
            resolve_recent(client, history_tracks(limit as usize)),
        );
        spinner.stop();

        let mut top: Vec<HomeSection> = Vec::new();
        let mut base: Vec<Entry> = Vec::new();
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        if let Some(tracks) = likes {
            // Not cached: this is an 8-row preview, and a partial cache would
            // keep the radio and the prompt from ever loading the full list.
            push_section(
                &mut top,
                &mut base,
                &mut seen,
                ICON_LIKES,
                "your likes",
                tracks,
            );
        }
        // Recently played (local history, resolved) — top-right, beside likes.
        if !recent.is_empty() {
            push_section(
                &mut top,
                &mut base,
                &mut seen,
                ICON_RECENT,
                "recently played",
                recent,
            );
        }
        if let Some(tracks) = trending {
            push_section(
                &mut top,
                &mut base,
                &mut seen,
                ICON_TRENDING,
                "trending now",
                tracks,
            );
        }
        // The following feed — the real home page's core.
        if let Some(tracks) = stream {
            push_section(
                &mut top,
                &mut base,
                &mut seen,
                ICON_STREAM,
                "new from follows",
                tracks,
            );
        }

        // Fresh finds become the search panel's starting suggestions.
        let suggestions = fresh
            .map(|mut tracks| {
                Rng::from_entropy().shuffle(&mut tracks);
                tracks
            })
            .unwrap_or_default();

        self.last_selected = None;
        self.kind = ListKind::Tracks;
        self.title = "home".into();
        self.entries = merge_entries(&base, classify_entries(suggestions.clone()));

        if self.entries.is_empty() {
            self.tip("SoundCloud didn't answer — `home` to retry, `search <query>` to dig");
            // Recent playlists come from local history, so they still work
            // offline even when the home mix could not be fetched.
            self.emit(&recent_playlists_view(
                &self.theme,
                &crate::session::recent_playlists(),
                term_width(),
                5,
            ));
            return Ok(());
        }

        let current = self
            .playback
            .snapshot()
            .now_playing
            .as_ref()
            .map(|track| track.id);
        if self.interactive {
            // In the UI the fresh finds get a panel of their own (over a pipe
            // they fill the search panel below the others).
            push_section(
                &mut top,
                &mut base,
                &mut seen,
                ICON_SEARCH,
                &format!("fresh finds · {seed}"),
                suggestions.clone(),
            );
            let sections = Arc::new(top);
            let recent = Arc::new(crate::session::recent_playlists());
            let (render_sections, render_recent) = (Arc::clone(&sections), Arc::clone(&recent));
            let item = ui::Item::dynamic(move |ctx| {
                // Size the panels to the transcript so the whole mix fits on
                // one screen; a resize re-renders it.
                let chunks = render_sections.len().div_ceil(2);
                let (rows, recent_rows) = home_limits(
                    ctx.height + BOTTOM_BARS as usize + 1,
                    0,
                    chunks,
                    render_recent.len(),
                );
                let trimmed = trim_home_sections(&render_sections, rows);
                let mut out = profile_strip(&ctx.theme, me.as_ref());
                out.push_str(&home_view(&ctx.theme, &trimmed, ctx.current, None));
                out.push_str(&recent_playlists_view(
                    &ctx.theme,
                    &render_recent,
                    ctx.width,
                    recent_rows,
                ));
                out
            })
            .on_click(move |id| home_action(&sections, &recent, id));
            self.ui_push(item);
            return Ok(());
        }
        let profile = profile_strip(&self.theme, me.as_ref());
        {
            // Piped / non-interactive: render once, no raw mode, no shimmer.
            self.emit(&profile);
            self.emit(&home_view(&self.theme, &top, current, None));
            if !top.is_empty() {
                self.emitln(""); // breathing room before the search panel
            }
            let rows = to_rows(classify_entries(suggestions));
            let (panel, _) =
                search_panel(&self.theme, "", &rows, term_width(), current, None, None);
            self.emit(&panel);
            self.emit(&recent_playlists_view(
                &self.theme,
                &crate::session::recent_playlists(),
                term_width(),
                5,
            ));
            self.hint("`play <title words>` to listen · `home` for a new mix");
            if self.auth.is_none() {
                self.hint("`login` to add your likes & playlists · `account` for what's free");
            }
        }
        Ok(())
    }

    async fn open(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        if !matches!(self.kind, ListKind::Playlists | ListKind::Mixed) {
            self.error("`open` is for playlists — use `play <n>` for tracks");
            return Ok(());
        }
        let Some(index) = self.parse_index(arg, self.playlists.len()) else {
            return Ok(());
        };
        let id = self.playlists[index].id;
        self.open_playlist(id).await
    }

    /// Load a playlist / album and show its tracks as the current list.
    async fn open_playlist(&mut self, id: u64) -> Result<()> {
        self.next_page = None;
        let mut spinner = self.spinner("loading playlist");
        let result = self.client.playlist(id).await;
        spinner.stop();

        match result {
            Ok(full) => {
                crate::session::remember_playlist(&full);
                self.entries = classify_entries(full.tracks);
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = format!("{} — tracks", full.title);
                if self.entries.is_empty() {
                    self.tip("that playlist has no tracks");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    async fn alternates(&mut self) -> Result<()> {
        self.next_page = None;
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let query = format!("{} {}", track.artist(), track.title);

        let mut spinner = self.spinner("searching alternate uploads");
        let result = self.client.search_tracks(&query, 20).await;
        spinner.stop();

        match result {
            Ok(results) => {
                self.entries = classify_entries(results.collection)
                    .into_iter()
                    .filter(|entry| entry.track.id != track.id)
                    .collect();
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = format!("alternates for “{}”", track.title);
                if self.entries.is_empty() {
                    self.tip("no alternate uploads found");
                } else {
                    self.print_entries();
                    self.list_tip("`play <n>` to listen");
                }
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    // ------------------------------------------------------------ playback

    async fn play(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            let snapshot = self.playback.snapshot();
            if snapshot.paused {
                return self.resume().await;
            }
            if let Some(index) = self.last_selected {
                return self.play_entry(index).await;
            }
            self.error("what should I play?  `/play <song name>`, `<n>` or `<url>`");
            return Ok(());
        }

        // A URL, or a long numeric id, plays that exact track. Checked
        // before row numbers: `play 254112221` is an id, not row 254112221.
        let is_reference =
            arg.starts_with("http") || (arg.parse::<u64>().is_ok() && arg.len() >= 7);
        if is_reference {
            let mut spinner = self.spinner("resolving track");
            let resolved = resolve_track(&self.client, arg).await;
            spinner.stop();
            return match resolved {
                Ok(track) => self.play_track(track).await,
                Err(err) => {
                    self.error(&err.to_string());
                    Ok(())
                }
            };
        }

        let on_home = self.title == "home";
        if !on_home && let Ok(number) = arg.parse::<usize>() {
            if number >= 1 && number <= self.entries.len() {
                return self.play_entry(number - 1).await;
            }
            self.error(&format!(
                "no track {number} — the list has {}",
                self.entries.len()
            ));
            return Ok(());
        }

        if on_home && arg.parse::<u64>().is_ok() {
            self.error("home has no row numbers — `/play <song name>` for a radio");
            return Ok(());
        }

        // Otherwise the words name a song: play a radio of similar tracks.
        self.play_similar(arg).await
    }

    /// `/play <song name>` radio: find the song, then queue it plus tracks that
    /// are similar to it — SoundCloud's related tracks, more by the same artist,
    /// and matching entries from your likes.
    async fn play_similar(&mut self, query: &str) -> Result<()> {
        let query = query.trim();
        if query.is_empty() {
            self.error("what should I play?  e.g. `/play <song name>`");
            return Ok(());
        }
        let mut spinner = self.spinner("finding similar tracks");

        // Load likes lazily so the radio can draw on them.
        let mut likes = self.liked_tracks();
        if likes.is_empty()
            && self.auth.is_some()
            && let Ok(tracks) = self.client.me_likes(200, 0).await
        {
            self.set_likes(tracks.clone());
            likes = tracks;
        }

        // Seed: a liked track that matches the words, else the top search hit.
        let mut seed = likes
            .iter()
            .find(|track| track_matches(track, query))
            .cloned();
        if seed.is_none()
            && let Ok(results) = self.client.search_tracks(query, 10).await
        {
            seed = classify_entries(results.collection)
                .into_iter()
                .find(|entry| entry.skip.is_none())
                .map(|entry| entry.track);
        }
        let Some(seed) = seed else {
            spinner.stop();
            self.error(&format!("couldn't find “{query}” — try another name"));
            return Ok(());
        };
        let seed_id = seed.id;
        let artist = seed.artist().to_string();

        let mut pool: Vec<Track> = Vec::new();
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        seen.insert(seed_id);

        // SoundCloud's own related tracks.
        if let Ok(related) = self.client.related_tracks(seed_id, 20).await {
            for track in related {
                if seen.insert(track.id) {
                    pool.push(track);
                }
            }
        }
        // More by the same artist.
        if !artist.is_empty()
            && artist != "unknown artist"
            && let Ok(results) = self.client.search_tracks(&artist, 15).await
        {
            for entry in classify_entries(results.collection) {
                if entry.skip.is_none() && seen.insert(entry.track.id) {
                    pool.push(entry.track);
                }
            }
        }
        // Likes that match the name or share the artist.
        let liked: Vec<Track> = likes
            .iter()
            .filter(|track| track_matches(track, query) || track.artist() == artist)
            .cloned()
            .collect();
        for track in liked {
            if seen.insert(track.id) {
                pool.push(track);
            }
        }
        spinner.stop();

        if pool.is_empty() {
            self.error("no similar tracks found");
            return Ok(());
        }
        pool.truncate(30);

        let mut tracks = Vec::with_capacity(pool.len() + 1);
        tracks.push(seed.clone());
        tracks.extend(pool);
        // Register the radio so the monitor keeps extending it near the end.
        {
            let ids: std::collections::HashSet<u64> = tracks.iter().map(|t| t.id).collect();
            if let Ok(mut guard) = self.radio.lock() {
                *guard = Some(RadioState {
                    seed: seed.clone(),
                    ids,
                });
            }
        }
        self.entries = classify_entries(tracks.clone());
        self.kind = ListKind::Tracks;
        self.title = format!("similar to “{}”", seed.title);
        self.playback
            .send(PlaybackCmd::SetQueue { tracks, start: 0 });
        self.wait_for_track(seed_id).await;
        self.print_status();
        Ok(())
    }

    async fn play_track(&mut self, track: Track) -> Result<()> {
        self.entries = classify_entries(vec![track]);
        self.kind = ListKind::Tracks;
        self.title = "single track".into();
        self.play_entry(0).await
    }

    async fn play_entry(&mut self, index: usize) -> Result<()> {
        let Some(entry) = self.entries.get(index).cloned() else {
            self.error("nothing selected");
            return Ok(());
        };
        self.last_selected = Some(index);

        if entry.skip.is_some() {
            self.playback
                .send(PlaybackCmd::ForcePlay(Box::new(entry.track.clone())));
        } else {
            let tracks: Vec<Track> = self
                .entries
                .iter()
                .filter(|entry| entry.skip.is_none())
                .map(|entry| entry.track.clone())
                .collect();
            let start = tracks
                .iter()
                .position(|track| track.id == entry.track.id)
                .unwrap_or(0);
            self.playback.send(PlaybackCmd::SetQueue { tracks, start });
        }

        self.wait_for_track(entry.track.id).await;
        self.print_status();
        Ok(())
    }

    async fn force(&mut self, arg: &str) -> Result<()> {
        let index = if self.title == "home" {
            match match_entries(&self.entries, arg) {
                EntryMatch::One(index) => index,
                EntryMatch::Many(indices) => {
                    self.print_matches(arg, &indices);
                    return Ok(());
                }
                EntryMatch::None => {
                    self.error(&format!(
                        "nothing on home matches “{arg}” — try words from a title"
                    ));
                    return Ok(());
                }
            }
        } else {
            let Some(index) = self.parse_index(arg, self.entries.len()) else {
                return Ok(());
            };
            index
        };
        let track = self.entries[index].track.clone();
        self.last_selected = Some(index);
        let track_id = track.id;
        self.playback.send(PlaybackCmd::ForcePlay(Box::new(track)));
        self.wait_for_track(track_id).await;
        self.print_status();
        Ok(())
    }

    /// The animated live now-playing view (level bars + progress + controls).
    /// The bars are an animation scaled by volume, not an audio analysis.
    async fn live(&mut self) -> Result<()> {
        if self.playback.snapshot().now_playing.is_none() {
            self.tip("nothing playing — `play <title words>` first, then `live`");
            return Ok(());
        }
        if !self.interactive {
            // No raw mode over a pipe; fall back to the static status line.
            self.print_status();
            return Ok(());
        }
        let Some(ui) = self.ui.clone() else {
            return Ok(());
        };
        let mut page = ui::Page::open(&ui);
        let mut frame: u64 = 0;
        // Cache the rendered cover per track id (including failures, so a
        // missing cover isn't re-fetched every frame).
        let mut cover_cache: Option<(u64, Option<art::RenderedCover>)> = None;
        loop {
            let width = term_width();
            let snapshot = self.playback.snapshot();
            let active = snapshot.playing && !snapshot.paused;
            match &snapshot.now_playing {
                Some(track) => {
                    let stale = cover_cache.as_ref().is_none_or(|(id, _)| *id != track.id);
                    if stale {
                        // Cover art off: don't even fetch — text-only frame.
                        let rendered = if self.cover_art_enabled.load(Ordering::Relaxed) {
                            fetch_cover(track, &self.theme, width).await
                        } else {
                            None
                        };
                        cover_cache = Some((track.id, rendered));
                    }
                }
                None => cover_cache = None,
            }
            let cover = cover_cache.as_ref().and_then(|(_, cover)| cover.as_ref());
            let shimmer = self.shimmer_enabled.load(Ordering::Relaxed);
            let (block, _) = live_view(&self.theme, &snapshot, frame, width, cover, shimmer);
            page.show(block);
            if active {
                frame = frame.wrapping_add(1);
            }
            let Some(event) = page.next().await else {
                continue;
            };
            let action = match event {
                ui::PageEvent::Key(key) => live_key(key),
                ui::PageEvent::Wheel(delta) => LiveAction::Volume(-5.0 * delta as f64),
                ui::PageEvent::Click { id, frac, .. } => match id {
                    LIVE_SEEK => {
                        if snapshot.duration > 0.0 {
                            let target = (frac as f64).clamp(0.0, 1.0) * snapshot.duration;
                            self.playback.send(PlaybackCmd::SeekAbsolute(target));
                        }
                        LiveAction::None
                    }
                    LIVE_TOGGLE => LiveAction::TogglePause,
                    LIVE_NEXT => LiveAction::Next,
                    LIVE_PREV => LiveAction::Prev,
                    LIVE_QUIT => LiveAction::Exit,
                    _ => LiveAction::None,
                },
            };
            match action {
                LiveAction::Exit => break,
                LiveAction::TogglePause => self.playback.send(PlaybackCmd::TogglePause),
                LiveAction::Next => self.playback.send(PlaybackCmd::Next),
                LiveAction::Prev => self.playback.send(PlaybackCmd::Previous),
                LiveAction::Seek(delta) => self.playback.send(PlaybackCmd::SeekRelative(delta)),
                LiveAction::Volume(delta) => self.playback.send(PlaybackCmd::AdjustVolume(delta)),
                LiveAction::None => {}
            }
        }
        Ok(())
    }

    /// Print the current track's album art as terminal color blocks (ASCII
    /// when color is off).
    async fn cover(&mut self) -> Result<()> {
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first, then `cover`");
            return Ok(());
        };
        let Some(url) = track.cover_url("t500x500") else {
            self.tip("that track has no artwork");
            return Ok(());
        };
        let mut spinner = self.spinner("fetching artwork");
        let result = art::fetch_bytes(&url)
            .await
            .and_then(|bytes| art::decode(&bytes));
        spinner.stop();
        match result {
            Ok(img) => {
                let (cols, rows) = art::cover_size(term_width(), 48);
                let cover = art::render(&img, cols, rows, self.theme.enabled);
                self.emitln(&cover.lines.join("\n"));
                self.tip(&format!("{} — {}", track.title, track.artist()));
            }
            Err(err) => self.error(&format!("couldn't load artwork: {err}")),
        }
        Ok(())
    }

    /// Reload the last saved queue/position/modes and resume playing.
    async fn restore(&mut self) -> Result<()> {
        let Some(session) = crate::session::load() else {
            self.tip("no saved session — play something first");
            return Ok(());
        };
        if session.queue.is_empty() {
            self.tip("the saved session has no tracks");
            return Ok(());
        }
        let start = session.current.unwrap_or(0).min(session.queue.len() - 1);
        let track_id = session.queue[start].id;
        let position = session.position;
        self.playback.send(PlaybackCmd::SetQueue {
            tracks: session.queue,
            start,
        });
        self.playback.send(PlaybackCmd::SetVolume(session.volume));
        self.playback.send(PlaybackCmd::SetShuffle(session.shuffle));
        self.playback.send(PlaybackCmd::SetRepeat(session.repeat));
        self.wait_for_track(track_id).await;
        if position > 1.0 {
            // Absolute: the track has already played a little by now.
            self.playback.send(PlaybackCmd::SeekAbsolute(position));
        }
        self.success("restored your last session");
        self.print_status();
        Ok(())
    }

    /// Show the recently-played history.
    fn history(&self) {
        let history = crate::session::load()
            .map(|s| s.history)
            .unwrap_or_default();
        if history.is_empty() {
            self.tip("no history yet — play something");
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.emitln(&self.theme.accent_bold(" recently played"));
        for (index, entry) in history.iter().enumerate() {
            let ago = fmt_ago(now.saturating_sub(entry.played_at));
            self.emitln(&format!(
                " {}{:>2}  {} {}  {}",
                self.theme.dim(" "),
                index + 1,
                self.theme.bold(&entry.title),
                self.theme.dim(&format!("— {}", entry.artist)),
                self.theme.dim(&ago),
            ));
        }
        self.hint("search or `play <url>` to listen again");
    }

    async fn pause(&mut self) -> Result<()> {
        let snapshot = self.playback.snapshot();
        if snapshot.now_playing.is_none() {
            self.tip("nothing is playing");
            return Ok(());
        }
        if !snapshot.paused {
            self.playback.send(PlaybackCmd::TogglePause);
            self.settle().await;
        }
        self.print_status();
        Ok(())
    }

    async fn resume(&mut self) -> Result<()> {
        let snapshot = self.playback.snapshot();
        if snapshot.now_playing.is_none() {
            self.tip("nothing is playing");
            return Ok(());
        }
        if snapshot.paused {
            self.playback.send(PlaybackCmd::TogglePause);
            self.settle().await;
        }
        self.print_status();
        Ok(())
    }

    async fn toggle(&mut self) -> Result<()> {
        if self.playback.snapshot().now_playing.is_none() {
            self.tip("nothing is playing");
            return Ok(());
        }
        self.playback.send(PlaybackCmd::TogglePause);
        self.settle().await;
        self.print_status();
        Ok(())
    }

    async fn next(&mut self) -> Result<()> {
        let snapshot = self.playback.snapshot();
        if snapshot.now_playing.is_none() {
            self.tip("nothing is playing");
            return Ok(());
        }
        let previous = snapshot.now_playing.map(|track| track.id);
        self.playback.send(PlaybackCmd::Next);
        self.wait_for_change(previous).await;
        self.print_status();
        Ok(())
    }

    async fn prev(&mut self) -> Result<()> {
        let snapshot = self.playback.snapshot();
        if snapshot.now_playing.is_none() {
            self.tip("nothing is playing");
            return Ok(());
        }
        let previous = snapshot.now_playing.map(|track| track.id);
        self.playback.send(PlaybackCmd::Previous);
        self.wait_for_change(previous).await;
        self.print_status();
        Ok(())
    }

    /// `shuffle` toggles; `shuffle on|off` sets explicitly.
    fn shuffle_cmd(&mut self, arg: &str) {
        let on = match arg.trim().to_lowercase().as_str() {
            "" => !self.playback.snapshot().shuffle,
            "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            _ => {
                self.error("usage: shuffle [on|off]");
                return;
            }
        };
        self.playback.send(PlaybackCmd::SetShuffle(on));
        self.success(&format!("shuffle {}", if on { "on" } else { "off" }));
    }

    /// `repeat` cycles off→all→one; `repeat off|all|one` sets explicitly.
    fn repeat_cmd(&mut self, arg: &str) {
        let mode = match arg.trim().to_lowercase().as_str() {
            "" => self.playback.snapshot().repeat.cycle(),
            "off" => RepeatMode::Off,
            "all" => RepeatMode::All,
            "one" => RepeatMode::One,
            _ => {
                self.error("usage: repeat [off|all|one]");
                return;
            }
        };
        self.playback.send(PlaybackCmd::SetRepeat(mode));
        self.success(&format!("repeat {}", mode.label()));
    }

    /// Resolve a track from a row number, title words, id or URL — without
    /// playing it. Used by playnext / enqueue.
    async fn resolve_arg_track(&mut self, arg: &str) -> Option<Track> {
        let arg = arg.trim();
        if arg.is_empty() {
            self.error("which track?  e.g. `playnext <title words>` or a URL");
            return None;
        }
        if let Ok(number) = arg.parse::<usize>()
            && number >= 1
            && number <= self.entries.len()
        {
            return Some(self.entries[number - 1].track.clone());
        }
        match match_entries(&self.entries, arg) {
            EntryMatch::One(index) => return Some(self.entries[index].track.clone()),
            EntryMatch::Many(indices) => {
                self.print_matches(arg, &indices);
                return None;
            }
            EntryMatch::None => {}
        }
        match resolve_track(&self.client, arg).await {
            Ok(track) => Some(track),
            Err(err) => {
                self.error(&err.to_string());
                None
            }
        }
    }

    async fn playnext(&mut self, arg: &str) -> Result<()> {
        if let Some(track) = self.resolve_arg_track(arg).await {
            let title = track.title.clone();
            self.playback.send(PlaybackCmd::PlayNext(Box::new(track)));
            self.success(&format!("playing next: {title}"));
        }
        Ok(())
    }

    async fn enqueue(&mut self, arg: &str) -> Result<()> {
        if let Some(track) = self.resolve_arg_track(arg).await {
            let title = track.title.clone();
            self.playback.send(PlaybackCmd::Enqueue(Box::new(track)));
            self.success(&format!("added to queue: {title}"));
        }
        Ok(())
    }

    async fn seek(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            self.error("seek +10 | seek -10 | seek 1:12");
            return Ok(());
        }
        // `+n`/`-n` move relative; a bare time jumps there (absolute, so a
        // position that is a moment stale cannot skew the target).
        let command = if let Some(rest) = arg.strip_prefix('+') {
            parse_seconds(rest).map(PlaybackCmd::SeekRelative)
        } else if let Some(rest) = arg.strip_prefix('-') {
            parse_seconds(rest).map(|seconds| PlaybackCmd::SeekRelative(-seconds))
        } else {
            parse_seconds(arg).map(|target| PlaybackCmd::SeekAbsolute(target.max(0.0)))
        };

        match command {
            Ok(PlaybackCmd::SeekRelative(value) | PlaybackCmd::SeekAbsolute(value))
                if !value.is_finite() =>
            {
                self.error("that seek is not a finite number")
            }
            Ok(command) => {
                self.playback.send(command);
                self.settle().await;
                self.print_status();
            }
            Err(message) => self.error(&message),
        }
        Ok(())
    }

    async fn volume(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            self.print_status();
            return Ok(());
        }
        let command = if let Some(rest) = arg.strip_prefix('+') {
            parse_volume(rest).map(PlaybackCmd::AdjustVolume)
        } else if let Some(rest) = arg.strip_prefix('-') {
            parse_volume(rest).map(|value| PlaybackCmd::AdjustVolume(-value))
        } else {
            parse_volume(arg).map(PlaybackCmd::SetVolume)
        };

        match command {
            Ok(command) => {
                self.playback.send(command);
                self.settle().await;
                self.print_status();
            }
            Err(message) => self.error(&message),
        }
        Ok(())
    }

    fn open_web(&self) -> Result<()> {
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let Some(url) = track.permalink_url.clone() else {
            self.error("that track has no permalink");
            return Ok(());
        };
        match auth_flow::open_browser(&url) {
            Ok(()) => self.success(&format!("opened {url}")),
            Err(err) => self.error(&format!("could not open a browser: {err}")),
        }
        Ok(())
    }

    /// `/like` / `/unlike`: SoundCloud's API rejects like writes for this client
    /// (bot protection), so this opens the track in the browser — one click from
    /// liking it there.
    fn like_cmd(&self) -> Result<()> {
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let Some(url) = track.permalink_url.clone() else {
            self.error("that track has no permalink");
            return Ok(());
        };
        self.tip(
            "in-app likes are blocked by SoundCloud — opening the track to like it in your browser",
        );
        match auth_flow::open_browser(&url) {
            Ok(()) => self.success(&format!("opened {url}")),
            Err(err) => {
                self.error(&format!("could not open a browser: {err}"));
                self.emitln(&format!("  {url}"));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ account

    async fn login(&mut self) -> Result<()> {
        // Browser-first: open SoundCloud sign-in, wait for the session cookie,
        // then store it. (`scl login` still offers the paste-a-token option.)
        let theme = self.theme;
        let client = self.client.clone();
        let ui = self.ui.clone();
        let mut on_status = move |line: &str| {
            let line = format!("  {}", theme.dim(line));
            match &ui {
                Some(ui) => ui::push(ui, ui::Item::text(&line)),
                None => println!("{line}"),
            }
        };
        let _spinner = self.spinner("waiting for you to sign in in the browser");
        match auth_flow::login_with_browser(&client, &mut on_status).await {
            Ok(_) => {
                self.reload_auth();
                self.success("signed in");
            }
            Err(err) => {
                self.error(&format!(
                    "{err} — or run `scl login` to paste an oauth_token instead"
                ));
            }
        }
        Ok(())
    }

    fn logout(&mut self) -> Result<()> {
        crate::cli::logout()?;
        self.reload_auth();
        self.success("logged out");
        Ok(())
    }

    /// Show the current tier and what each level unlocks (works signed out too).
    fn account(&self) {
        self.emit(&account_view(&self.theme, self.auth.as_ref()));
    }

    async fn whoami(&mut self) -> Result<()> {
        if !self.require_auth("whoami") {
            return Ok(());
        }
        match self.client.me().await {
            Ok(user) => {
                self.emitln(&format!(
                    "{}  {}",
                    self.theme.accent_bold(&format!("@{}", user.username)),
                    self.theme.dim(
                        &user
                            .plan
                            .as_deref()
                            .map(|plan| format!("plan {plan}"))
                            .unwrap_or_else(|| "no plan".into())
                    )
                ));
                if let Some(permalink) = user.permalink_url {
                    self.emitln(&self.theme.dim(&permalink));
                }
                self.emitln(&self.theme.dim(&format!(
                    "{} followers · {} tracks",
                    user.followers_count.unwrap_or(0),
                    user.track_count.unwrap_or(0)
                )));
            }
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// Set the active palette: shared with the UI loop, and the transcript's
    /// printed lines are recolored to match.
    fn apply_theme(&mut self, theme: Theme) {
        if let Some(ui) = &self.ui {
            ui::retheme(ui, &self.theme, &theme);
        }
        self.theme = theme;
        if let Ok(mut shared) = self.theme_shared.lock() {
            *shared = theme;
        }
    }

    /// The preset list; in the UI clicking a row switches to that theme.
    fn emit_theme_list(&self) {
        let list = theme_list(&self.theme);
        if !self.ui_push(ui::Item::text(&list).on_click(|id| {
            PRESETS
                .get(id as usize)
                .map(|preset| ui::Action::Run(format!("theme {}", preset.name)))
        })) {
            print!("{}", tui::strip_hits(&list));
        }
    }

    /// List the built-in themes, or switch to one (saved as `[theme] name`
    /// in config.toml).
    fn theme_cmd(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            self.emit_theme_list();
            self.hint("click one, or `/themes` to pick interactively — the choice is saved");
            return Ok(());
        }
        match Theme::named(arg) {
            Some(mut theme) => {
                theme.enabled = self.theme.enabled;
                self.apply_theme(theme);
                let _ = crate::config::write_theme_name(self.theme.name);
                self.success(&format!("theme set to {} (saved)", self.theme.name));
                // A palette preview so the change is visible right away.
                self.emitln(&format!(
                    "  {} {} {} {} {}",
                    self.theme.accent("accent"),
                    self.theme.muted("muted"),
                    self.theme.dim("dim"),
                    self.theme.ok("ok"),
                    self.theme.error("error"),
                ));
            }
            None => {
                self.error(&format!("unknown theme {arg:?}"));
                self.tip(&format!("try one of: {}", theme_names().join(", ")));
            }
        }
        Ok(())
    }

    /// The interactive settings page: ↑/↓ to move, Enter/Space to flip a toggle,
    /// Esc to leave. Over a pipe it just prints the current values.
    async fn settings_page(&mut self) -> Result<()> {
        let items: Vec<(&'static str, &'static str, Arc<AtomicBool>)> = vec![
            (
                "Bottom player bar",
                "player_bar",
                Arc::clone(&self.player_enabled),
            ),
            (
                "Live suggestions",
                "suggestions",
                Arc::clone(&self.suggestions_enabled),
            ),
            (
                "Shimmer animation",
                "shimmer",
                Arc::clone(&self.shimmer_enabled),
            ),
            (
                "Cover art in views",
                "cover_art",
                Arc::clone(&self.cover_art_enabled),
            ),
            (
                "Auto radio extend",
                "radio",
                Arc::clone(&self.radio_enabled),
            ),
            (
                "Home mix on launch",
                "home_on_launch",
                Arc::clone(&self.home_enabled),
            ),
            ("Mouse support", "mouse", Arc::clone(&self.mouse_enabled)),
        ];
        // Numeric value rows: (label, spec, shared value).
        let values: Vec<(&'static str, &ValueSpec, Arc<AtomicUsize>)> = vec![
            (
                "History length",
                &HISTORY_CAP_SPEC,
                Arc::clone(&self.history_cap),
            ),
            (
                "Startup volume",
                &VOLUME_SPEC,
                Arc::clone(&self.startup_volume),
            ),
            (
                "Search results",
                &SEARCH_LIMIT_SPEC,
                Arc::clone(&self.search_limit),
            ),
        ];
        if !self.interactive {
            for (label, _, flag) in &items {
                let state = if flag.load(Ordering::Relaxed) {
                    self.theme.ok("[on ]")
                } else {
                    self.theme.dim("[off]")
                };
                self.emitln(&format!("{state} {label}"));
            }
            for (label, _, value) in &values {
                let raw = value.load(Ordering::Relaxed);
                self.emitln(&format!(
                    "{} {label}",
                    self.theme.accent(&format!("[{raw:>3}]"))
                ));
            }
            self.emitln(&format!(
                "{} Color theme: {}",
                self.theme.dim("->"),
                self.theme.name
            ));
            self.emitln(&self.theme.dim("interactive: type `settings` in the app — ↑/↓ move · Enter toggle/cycle · ←/→ values"));
            return Ok(());
        }
        let Some(ui) = self.ui.clone() else {
            return Ok(());
        };
        let mut page = ui::Page::open(&ui);
        let mut selected = 0usize;
        let mut tick: u64 = 0;
        loop {
            let width = term_width();
            let snapshot: Vec<SettingRow> = items
                .iter()
                .map(|(label, _, flag)| SettingRow::Toggle {
                    label: (*label).to_string(),
                    on: flag.load(Ordering::Relaxed),
                })
                .chain(values.iter().map(|(label, _, value)| SettingRow::Value {
                    label: (*label).to_string(),
                    value: value.load(Ordering::Relaxed),
                }))
                .collect();
            let (block, _) = settings_view(&self.theme, &snapshot, selected, width, tick);
            page.show(block);
            tick = tick.wrapping_add(1);
            let Some(key) = page.next_key(&mut selected).await else {
                continue;
            };
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let n_toggles = items.len();
            let theme_row = n_toggles + values.len();
            selected = selected.min(theme_row);
            match key.code {
                KeyCode::Up => selected = selected.saturating_sub(1),
                KeyCode::Down => selected = (selected + 1).min(theme_row),
                KeyCode::Left | KeyCode::Char('-') => {
                    // Value rows only: step down, clamped, persisted.
                    if selected >= n_toggles && selected < theme_row {
                        let (_, spec, value) = &values[selected - n_toggles];
                        let new = step_value(spec, value.load(Ordering::Relaxed), -1);
                        value.store(new, Ordering::Relaxed);
                        let _ = (spec.persist)(new);
                        if spec.key == "volume" {
                            self.playback.send(PlaybackCmd::SetVolume(new as f64));
                        }
                    }
                }
                KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=') => {
                    if selected >= n_toggles && selected < theme_row {
                        let (_, spec, value) = &values[selected - n_toggles];
                        let new = step_value(spec, value.load(Ordering::Relaxed), 1);
                        value.store(new, Ordering::Relaxed);
                        let _ = (spec.persist)(new);
                        if spec.key == "volume" {
                            self.playback.send(PlaybackCmd::SetVolume(new as f64));
                        }
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    if selected == theme_row {
                        // Cycle to the next theme preset (live preview).
                        let current = PRESETS
                            .iter()
                            .position(|preset| preset.name == self.theme.name)
                            .unwrap_or(0);
                        let next = (current + 1) % PRESETS.len();
                        if let Some(mut theme) = Theme::named(PRESETS[next].name) {
                            theme.enabled = self.theme.enabled;
                            self.apply_theme(theme);
                            let _ = crate::config::write_theme_name(self.theme.name);
                        }
                    } else if selected >= n_toggles {
                        // A value row: Enter cycles through the presets.
                        let (_, spec, value) = &values[selected - n_toggles];
                        let new = next_preset(spec, value.load(Ordering::Relaxed));
                        value.store(new, Ordering::Relaxed);
                        let _ = (spec.persist)(new);
                        if spec.key == "volume" {
                            self.playback.send(PlaybackCmd::SetVolume(new as f64));
                        }
                    } else {
                        let (_, key, flag) = &items[selected];
                        let new = !flag.load(Ordering::Relaxed);
                        flag.store(new, Ordering::Relaxed);
                        let _ = crate::config::write_setting(key, new);
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => break,
                KeyCode::Char('c') if ctrl => break,
                _ => {}
            }
        }
        Ok(())
    }

    /// The interactive themes page: ↑/↓ to move, Enter to apply a preset (live
    /// preview), Esc to leave. Over a pipe it prints the theme list.
    async fn themes_page(&mut self) -> Result<()> {
        if !self.interactive {
            self.emit(&theme_list(&self.theme));
            return Ok(());
        }
        let mut selected = PRESETS
            .iter()
            .position(|preset| preset.name == self.theme.name)
            .unwrap_or(0);
        let Some(ui) = self.ui.clone() else {
            return Ok(());
        };
        let mut page = ui::Page::open(&ui);
        let mut tick: u64 = 0;
        // Moving the selection previews that preset on the whole picker
        // (frame, text, swatches); Esc restores the saved one.
        let mut preview: Option<Theme> = None;
        loop {
            let width = term_width();
            let shown = preview.unwrap_or(self.theme);
            let (block, _) = themes_view(&shown, self.theme.name, selected, width, tick);
            page.show(block);
            tick = tick.wrapping_add(1);
            let Some(key) = page.next_key(&mut selected).await else {
                continue;
            };
            // A click can name a row of a frame drawn before the list changed.
            selected = selected.min(PRESETS.len() - 1);
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Up => {
                    selected = selected.saturating_sub(1);
                    preview = preview_theme(selected, self.theme.enabled);
                }
                KeyCode::Down => {
                    selected = (selected + 1).min(PRESETS.len() - 1);
                    preview = preview_theme(selected, self.theme.enabled);
                }
                KeyCode::Enter => {
                    if let Some(mut theme) = Theme::named(PRESETS[selected].name) {
                        theme.enabled = self.theme.enabled;
                        self.apply_theme(theme);
                        let _ = crate::config::write_theme_name(self.theme.name);
                    }
                    preview = None;
                }
                // Leaving drops the preview: self.theme was never touched.
                KeyCode::Esc | KeyCode::Char('q') => break,
                KeyCode::Char('c') if ctrl => break,
                _ => {}
            }
        }
        Ok(())
    }

    /// Generic interactive track list (used by the queue page): ↑/↓ to move,
    /// Enter plays the highlighted track and queues the list, Esc to leave.
    async fn track_list_page(
        &mut self,
        title: &str,
        mut tracks: Vec<Track>,
        current: Option<u64>,
        queue: bool,
    ) -> Result<()> {
        if tracks.is_empty() {
            self.tip("nothing here yet");
            return Ok(());
        }
        if !self.interactive {
            let rows: Vec<TrackRow> = tracks
                .iter()
                .cloned()
                .map(|track| TrackRow { track, skip: None })
                .collect();
            self.emit(&track_table(&self.theme, title, &rows, current));
            return Ok(());
        }
        let mut selected = tracks
            .iter()
            .position(|track| Some(track.id) == current)
            .unwrap_or(0);
        let mut play_index: Option<usize> = None;
        {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tick: u64 = 0;
            loop {
                let width = term_width();
                let (block, _) = track_list_view(
                    &self.theme,
                    title,
                    &tracks,
                    selected,
                    current,
                    width,
                    tick,
                    queue,
                );
                page.show(block);
                tick = tick.wrapping_add(1);
                let Some(key) = page.next_key(&mut selected).await else {
                    continue;
                };
                // A click can name a row of a frame drawn before the list changed.
                selected = selected.min(tracks.len().saturating_sub(1));
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(tracks.len() - 1),
                    KeyCode::Enter => {
                        play_index = Some(selected);
                        break;
                    }
                    // Remove the highlighted queue entry (queue page only).
                    KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Delete if queue => {
                        if !tracks.is_empty() {
                            self.playback.send(PlaybackCmd::RemoveAt(selected));
                            tracks.remove(selected.min(tracks.len() - 1));
                            if tracks.is_empty() {
                                break;
                            }
                            selected = selected.min(tracks.len() - 1);
                        }
                    }
                    // Drop the whole queue and stop (queue page only).
                    KeyCode::Char('c') if !ctrl && queue => {
                        self.playback.send(PlaybackCmd::ClearQueue);
                        break;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('c') if ctrl => break,
                    _ => {}
                }
            }
        }
        if let Some(index) = play_index {
            let id = tracks[index].id;
            self.playback.send(PlaybackCmd::SetQueue {
                tracks,
                start: index,
            });
            self.wait_for_track(id).await;
            self.print_status();
        }
        Ok(())
    }

    /// The queue page: the current play queue as an interactive list.
    async fn queue_page(&mut self) -> Result<()> {
        let snapshot = self.playback.snapshot();
        if snapshot.queue.is_empty() {
            self.tip("queue is empty — `/play` something first");
            return Ok(());
        }
        let current = snapshot.now_playing.as_ref().map(|track| track.id);
        self.track_list_page("queue", snapshot.queue, current, true)
            .await
    }

    /// The history page: recently played tracks; Enter resolves and plays one.
    async fn history_page(&mut self) -> Result<()> {
        let history = crate::session::load()
            .map(|session| session.history)
            .unwrap_or_default();
        if history.is_empty() {
            self.tip("no history yet — play something");
            return Ok(());
        }
        if !self.interactive {
            self.history();
            return Ok(());
        }
        let mut selected = 0usize;
        let mut chosen: Option<usize> = None;
        {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tick: u64 = 0;
            loop {
                let width = term_width();
                let (block, _) = history_view(&self.theme, &history, selected, width, tick);
                page.show(block);
                tick = tick.wrapping_add(1);
                let Some(key) = page.next_key(&mut selected).await else {
                    continue;
                };
                // A click can name a row of a frame drawn before the list changed.
                selected = selected.min(history.len().saturating_sub(1));
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(history.len() - 1),
                    KeyCode::Enter => {
                        chosen = Some(selected);
                        break;
                    }
                    KeyCode::Char('x') => {
                        if let Some(mut session) = crate::session::load() {
                            crate::session::clear_history(&mut session);
                        }
                        // snapshot can't refresh in-place; exit (history is now empty)
                        break;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('c') if ctrl => break,
                    _ => {}
                }
            }
        }
        if let Some(index) = chosen {
            let id = history[index].id;
            match self.client.track(id).await {
                Ok(track) => self.play_track(track).await?,
                Err(err) => self.error(&err.to_string()),
            }
        }
        Ok(())
    }

    /// `/profile [@username]` — a SoundCloud-style profile page (avatar, stats,
    /// plan) over the user's popular tracks. ↑/↓ to pick, Enter plays, Esc leaves.
    /// `profile [@user]` — the user's page, laid out like the site's: the
    /// banner with the round avatar and name over it, the stats and bio,
    /// then tabs (popular, tracks, albums, playlists, likes, and history on
    /// your own profile). Clicking a row plays it or opens the playlist.
    async fn profile_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let mut spinner = self.spinner("loading profile");
        let user = match self.find_user(arg).await {
            Ok(user) => user,
            Err(message) => {
                spinner.stop();
                self.error(&message);
                return Ok(());
            }
        };
        let own = self.own_user_id() == Some(user.id);
        let art_on = self.cover_art_enabled.load(Ordering::Relaxed);
        let client = &self.client;
        let id = user.id;
        let (popular, uploads, albums, playlists, likes, history, avatar, banner) = tokio::join!(
            bounded(client.user_toptracks(id, 30)),
            bounded(client.user_tracks(id, 50, 0)),
            bounded(client.user_albums(id, 30)),
            bounded(client.user_playlists(id, 30)),
            bounded(client.user_likes(id, 100, 0)),
            async {
                if own {
                    Some(profile_history(client).await)
                } else {
                    None
                }
            },
            fetch_profile_image(art_on.then(|| user.avatar_url.clone()).flatten(), 160),
            fetch_profile_image(
                art_on
                    .then(|| user.header_url().map(str::to_string))
                    .flatten(),
                480,
            ),
        );
        spinner.stop();

        let uploads = uploads.unwrap_or_default();
        // The site's "popular tracks" are the top tracks by play count; fall
        // back to the uploads when that list is empty.
        let popular = popular
            .filter(|tracks| !tracks.is_empty())
            .unwrap_or_else(|| uploads.clone());
        let mut tabs = vec![
            ProfileTabData::tracks("popular", None, popular),
            ProfileTabData::tracks("tracks", user.track_count, uploads),
            ProfileTabData::playlists("albums", None, albums.unwrap_or_default()),
            ProfileTabData::playlists(
                "playlists",
                user.playlist_count,
                playlists.unwrap_or_default(),
            ),
            ProfileTabData::tracks("likes", user.likes_count, likes.unwrap_or_default()),
        ];
        if let Some((tracks, synced)) = history {
            let mut tab = ProfileTabData::tracks("history", None, tracks);
            if !synced {
                tab.note = Some("played in scl on this computer");
            }
            tabs.push(tab);
        }
        let profile = Profile {
            user,
            tabs,
            avatar,
            banner,
        };

        if !self.interactive {
            self.emit(&profile_print(&self.theme, &profile, term_width()));
            return Ok(());
        }

        let outcome = {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tab = 0usize;
            let mut selected = vec![0usize; profile.tabs.len()];
            let mut banner_cache: Option<(BannerKey, Vec<String>)> = None;
            let mut tick: u64 = 0;
            let mut outcome = ProfileOutcome::Close;
            loop {
                let width = term_width();
                let height = tui::terminal_size().1 as usize;
                let layout =
                    profile_layout(height, profile.has_art(), bio_lines(&profile.user, 2).len());
                let key: BannerKey = (width, layout.art_rows, self.theme.enabled, self.theme.name);
                if banner_cache.as_ref().map(|(k, _)| *k) != Some(key) {
                    let lines = profile_banner(
                        &self.theme,
                        &profile,
                        width.saturating_sub(2),
                        layout.art_rows,
                    );
                    banner_cache = Some((key, lines));
                }
                let banner = banner_cache
                    .as_ref()
                    .map(|(_, lines)| lines.as_slice())
                    .unwrap_or(&[]);
                let current = self.playback.snapshot().now_playing.as_ref().map(|t| t.id);
                let view = ProfileView {
                    tab,
                    selected: selected[tab],
                    layout,
                    current,
                    tick,
                };
                page.show(profile_view(&self.theme, &profile, banner, &view, width).0);
                tick = tick.wrapping_add(1);
                let Some(event) = page.next().await else {
                    continue;
                };
                let tabs = profile.tabs.len();
                let items = profile.tabs[tab].len();
                let last = items.saturating_sub(1);
                let sel = &mut selected[tab];
                // A click can name a row of a frame drawn before a resize.
                *sel = (*sel).min(last);
                match event {
                    ui::PageEvent::Key(key) => {
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        match key.code {
                            KeyCode::Up => *sel = sel.saturating_sub(1),
                            KeyCode::Down => *sel = (*sel + 1).min(last),
                            KeyCode::PageUp => *sel = sel.saturating_sub(layout.list_rows.max(1)),
                            KeyCode::PageDown => *sel = (*sel + layout.list_rows.max(1)).min(last),
                            KeyCode::Home => *sel = 0,
                            KeyCode::End => *sel = last,
                            KeyCode::Left | KeyCode::BackTab => tab = (tab + tabs - 1) % tabs,
                            KeyCode::Right | KeyCode::Tab => tab = (tab + 1) % tabs,
                            KeyCode::Char(c @ '1'..='9') => {
                                let index = c as usize - '1' as usize;
                                if index < tabs {
                                    tab = index;
                                }
                            }
                            KeyCode::Char('f') => {
                                outcome = ProfileOutcome::People { following: false };
                                break;
                            }
                            KeyCode::Char('F') => {
                                outcome = ProfileOutcome::People { following: true };
                                break;
                            }
                            KeyCode::Enter if items > 0 => {
                                outcome = ProfileOutcome::Open { tab, index: *sel };
                                break;
                            }
                            KeyCode::Delete | KeyCode::Char('a') => {
                                self.profile_enqueue(&profile.tabs[tab], *sel);
                            }
                            KeyCode::Esc | KeyCode::Char('q') => break,
                            KeyCode::Char('c') if ctrl => break,
                            _ => {}
                        }
                    }
                    ui::PageEvent::Click { id, right, .. } => match id {
                        PROFILE_FOLLOWERS_HIT | PROFILE_FOLLOWING_HIT => {
                            outcome = ProfileOutcome::People {
                                following: id == PROFILE_FOLLOWING_HIT,
                            };
                            break;
                        }
                        PROFILE_TAB_PREV => tab = (tab + tabs - 1) % tabs,
                        PROFILE_TAB_NEXT => tab = (tab + 1) % tabs,
                        id if id >= PROFILE_TAB_HIT => {
                            let index = (id - PROFILE_TAB_HIT) as usize;
                            if index < tabs {
                                tab = index;
                            }
                        }
                        id if (id as usize) < items => {
                            *sel = id as usize;
                            if right {
                                self.profile_enqueue(&profile.tabs[tab], *sel);
                            } else {
                                outcome = ProfileOutcome::Open { tab, index: *sel };
                                break;
                            }
                        }
                        _ => {}
                    },
                    ui::PageEvent::Wheel(delta) => {
                        *sel = if delta < 0 {
                            sel.saturating_sub(1)
                        } else {
                            (*sel + 1).min(last)
                        };
                    }
                }
            }
            outcome
        };

        match outcome {
            ProfileOutcome::Close => {}
            ProfileOutcome::People { following } => {
                Box::pin(self.user_list(&profile.user, following)).await?;
            }
            ProfileOutcome::Open { tab, index } => match &profile.tabs[tab].items {
                ProfileItems::Tracks(tracks) => {
                    let Some(track) = tracks.get(index) else {
                        return Ok(());
                    };
                    let id = track.id;
                    self.playback.send(PlaybackCmd::SetQueue {
                        tracks: tracks.clone(),
                        start: index,
                    });
                    self.wait_for_track(id).await;
                    self.print_status();
                }
                ProfileItems::Playlists(playlists) => {
                    if let Some(playlist) = playlists.get(index) {
                        self.open_playlist(playlist.id).await?;
                    }
                }
            },
        }
        Ok(())
    }

    /// Right-click / `a` on a profile row: queue the track.
    fn profile_enqueue(&self, tab: &ProfileTabData, index: usize) {
        let ProfileItems::Tracks(tracks) = &tab.items else {
            return;
        };
        let Some(track) = tracks.get(index) else {
            return;
        };
        self.playback
            .send(PlaybackCmd::Enqueue(Box::new(track.clone())));
        if let Some(ui) = &self.ui {
            ui::toast(ui, format!("+ queued “{}”", track.title));
        }
    }

    /// The signed-in account's id, also after the session expired (the token
    /// file keeps it), so `profile` still finds your own page.
    fn own_user_id(&self) -> Option<u64> {
        self.auth
            .as_ref()
            .and_then(|auth| auth.user_id)
            .or_else(|| auth::read_auth().and_then(|auth| auth.user_id))
    }

    /// Find a user by handle. `@name` is the profile link's permalink
    /// (`soundcloud.com/name`), which is unique, so it is resolved exactly
    /// first: display names are not (yours can be “A” while the link says
    /// something else). Also takes a pasted profile link, a numeric id, or
    /// nothing for your own profile; a free-text name falls back to search.
    async fn find_user(&self, handle: &str) -> std::result::Result<User, String> {
        let handle = profile_handle(handle);
        if handle.is_empty() {
            if let Ok(me) = self.client.me().await {
                return Ok(me);
            }
            if let Some(id) = self.own_user_id()
                && let Ok(me) = self.client.user(id).await
            {
                return Ok(me);
            }
            return Err("sign in (`/login`) to see your own profile — or `/profile <name>`".into());
        }
        if is_permalink(&handle) {
            let url = format!("https://soundcloud.com/{}", handle.to_lowercase());
            if let Ok(Resolved::User(user)) = self.client.resolve_url(&url).await {
                return Ok(user);
            }
        }
        if let Ok(id) = handle.parse::<u64>()
            && let Ok(user) = self.client.user(id).await
        {
            return Ok(user);
        }
        let users = self
            .client
            .search_users(&handle, 20)
            .await
            .map_err(|err| err.to_string())?
            .collection;
        pick_user(users, &handle).ok_or_else(|| format!("no user “{handle}”"))
    }

    /// [`Self::find_user`] for the list commands (`likes @x`, `followers @x`…).
    async fn resolve_user(&self, handle: &str) -> Option<User> {
        self.find_user(handle).await.ok()
    }

    /// A scrollable list of users (followers / following). Enter opens a profile.
    async fn users_page(&mut self, title: &str, users: Vec<User>) -> Result<()> {
        if users.is_empty() {
            self.tip("nobody here yet");
            return Ok(());
        }
        if !self.interactive {
            self.emitln(&self.theme.accent_bold(&format!(" {title}")));
            for user in users.iter().take(30) {
                let mut line = format!("· @{}", user.username);
                if let Some(n) = user.followers_count {
                    line.push_str(&format!("  · {n} followers"));
                }
                self.emitln(&line);
            }
            return Ok(());
        }
        let mut selected = 0usize;
        let mut chosen: Option<String> = None;
        {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tick: u64 = 0;
            loop {
                let width = term_width();
                let (block, _) = users_view(&self.theme, title, &users, selected, width, tick);
                page.show(block);
                tick = tick.wrapping_add(1);
                let Some(key) = page.next_key(&mut selected).await else {
                    continue;
                };
                // A click can name a row of a frame drawn before the list changed.
                selected = selected.min(users.len().saturating_sub(1));
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(users.len() - 1),
                    KeyCode::Enter => {
                        chosen = Some(user_handle(&users[selected.min(users.len() - 1)]));
                        break;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('c') if ctrl => break,
                    _ => {}
                }
            }
        }
        if let Some(name) = chosen {
            self.profile_page(&name).await?;
        }
        Ok(())
    }

    /// `followers @user` / `following @user` — a scrollable user list.
    async fn followers_page(&mut self, arg: &str, following: bool) -> Result<()> {
        self.next_page = None;
        let user = match self.find_user(arg).await {
            Ok(user) => user,
            Err(message) => {
                self.error(&message);
                return Ok(());
            }
        };
        self.user_list(&user, following).await
    }

    /// The people `user` follows (`following`) or who follow them.
    async fn user_list(&mut self, user: &User, following: bool) -> Result<()> {
        self.next_page = None;
        let fetched = if following {
            self.client.user_followings_page(user.id, 100).await
        } else {
            self.client.user_followers_page(user.id, 100).await
        };
        match fetched {
            Ok(collection) => {
                let title = if following {
                    format!("@{} follows", user_handle(user))
                } else {
                    format!("followers of @{}", user_handle(user))
                };
                self.title = title.clone();
                self.users_cache = collection.collection;
                self.next_page = collection.next_href.map(|href| NextPage {
                    href,
                    kind: PageKind::Users,
                });
                self.users_page(&title, self.users_cache.clone()).await
            }
            Err(err) => {
                self.error(&err.to_string());
                Ok(())
            }
        }
    }

    /// `likes @user` — a scrollable list of that user's liked tracks.
    async fn user_likes_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let handle = arg.trim().trim_start_matches('@').to_string();
        let Some(user) = self.resolve_user(&handle).await else {
            self.error(&format!("no user “{handle}”"));
            return Ok(());
        };
        match self.client.user_likes_page(user.id, 100).await {
            Ok(collection) => {
                let title = format!("likes of @{}", user.username);
                let current = self.playback.snapshot().now_playing.as_ref().map(|t| t.id);
                self.entries = classify_entries(collection.collection.clone());
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = title.clone();
                self.next_page = collection.next_href.map(|href| NextPage {
                    href,
                    kind: PageKind::Likes,
                });
                self.track_list_page(&title, collection.collection, current, false)
                    .await
            }
            Err(err) => {
                self.error(&err.to_string());
                Ok(())
            }
        }
    }

    /// `tracks @user` — that user's uploads as a scrollable list.
    async fn user_tracks_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let handle = arg.trim().trim_start_matches('@').to_string();
        let Some(user) = self.resolve_user(&handle).await else {
            self.error(&format!("no user “{handle}”"));
            return Ok(());
        };
        match self.client.user_tracks_page(user.id, 100, 0).await {
            Ok(collection) => {
                let title = format!("tracks by @{}", user.username);
                let current = self.playback.snapshot().now_playing.as_ref().map(|t| t.id);
                self.entries = classify_entries(collection.collection.clone());
                self.last_selected = None;
                self.kind = ListKind::Tracks;
                self.title = title.clone();
                self.next_page = collection.next_href.map(|href| NextPage {
                    href,
                    kind: PageKind::Tracks,
                });
                // After the page closes, the previous-view rebuild should show
                // the list we just loaded (the entries are this list now).
                self.track_list_page(&title, collection.collection, current, false)
                    .await
            }
            Err(err) => {
                self.error(&err.to_string());
                Ok(())
            }
        }
    }

    /// `info` (or `info <n>`) — a read-only info page: genre, plays, likes,
    /// upload date, tags and the description.
    fn info_page(&mut self, arg: &str) -> Result<()> {
        let track = match arg.trim().parse::<usize>() {
            Ok(number) if number >= 1 => self
                .entries
                .get(number - 1)
                .map(|entry| entry.track.clone()),
            _ => self.current_track(),
        };
        let Some(track) = track else {
            self.tip("play or select a track first — or `info <n>`");
            return Ok(());
        };
        let (block, _) = track_info_view(&self.theme, &track, term_width());
        self.emit(&block);
        Ok(())
    }

    /// `comments` — a read-only, scrollable comment thread for the current track.
    async fn comments_page(&mut self) -> Result<()> {
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        let mut spinner = self.spinner("loading comments");
        let result = self.client.track_comments(track.id, 100).await;
        spinner.stop();
        let comments = match result {
            Ok(comments) => comments,
            Err(err) => {
                self.error(&err.to_string());
                return Ok(());
            }
        };
        let title = format!("comments · {}", track.title);
        if !self.interactive {
            let (block, _) = comments_view(&self.theme, &title, &comments, 0, term_width(), 0);
            self.emit(&block);
            return Ok(());
        }
        let mut selected = 0usize;
        let mut seek_to: Option<f64> = None;
        {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tick: u64 = 0;
            loop {
                let width = term_width();
                let (block, _) =
                    comments_view(&self.theme, &title, &comments, selected, width, tick);
                page.show(block);
                tick = tick.wrapping_add(1);
                let Some(key) = page.next_key(&mut selected).await else {
                    continue;
                };
                // A click can name a row of a frame drawn before the list changed.
                selected = selected.min(comments.len().saturating_sub(1));
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => {
                        selected = (selected + 1).min(comments.len().saturating_sub(1));
                    }
                    KeyCode::Enter => {
                        // Comment timestamps are playhead positions.
                        seek_to = comments
                            .get(selected)
                            .and_then(|comment| comment.timestamp)
                            .map(|ms| ms as f64 / 1000.0);
                        if seek_to.is_some() {
                            break;
                        }
                    }
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('c') if ctrl => break,
                    _ => {}
                }
            }
        }
        if let Some(seconds) = seek_to {
            // The comments may be for the selected track, not the one
            // playing: start it first so the seek lands in the right song.
            let playing = self.playback.snapshot().now_playing.map(|now| now.id);
            if playing != Some(track.id) {
                self.play_track(track).await?;
            }
            self.playback.send(PlaybackCmd::SeekAbsolute(seconds));
            if self.playback.snapshot().paused {
                self.playback.send(PlaybackCmd::TogglePause);
            }
            self.success(&format!("jumped to {}", fmt_time(seconds)));
        }
        Ok(())
    }

    /// `likers` — who liked the current track, as a scrollable user list.
    async fn likers_page(&mut self) -> Result<()> {
        self.next_page = None;
        let Some(track) = self.current_track() else {
            self.tip("play or select a track first");
            return Ok(());
        };
        match self.client.track_likers(track.id, 100).await {
            Ok(users) => {
                let title = format!("liked by · {}", track.title);
                self.users_page(&title, users).await
            }
            Err(err) => {
                self.error(&err.to_string());
                Ok(())
            }
        }
    }

    /// `top @user` — that user's top tracks (by play count).
    async fn user_toptracks_page(&mut self, arg: &str) -> Result<()> {
        self.next_page = None;
        let handle = arg.trim().trim_start_matches('@').to_string();
        let Some(user) = self.resolve_user(&handle).await else {
            self.error(&format!("no user “{handle}”"));
            return Ok(());
        };
        match self.client.user_toptracks(user.id, 100).await {
            Ok(tracks) => {
                let title = format!("top tracks by @{}", user.username);
                let current = self.playback.snapshot().now_playing.as_ref().map(|t| t.id);
                self.track_list_page(&title, tracks, current, false).await
            }
            Err(err) => {
                self.error(&err.to_string());
                Ok(())
            }
        }
    }

    /// `suggest <query>` — SoundCloud's search autocomplete.
    async fn suggest(&mut self, arg: &str) -> Result<()> {
        let query = arg.trim();
        if query.is_empty() {
            self.error("usage: `suggest <query>`");
            return Ok(());
        }
        match self.client.search_queries(query, 9).await {
            Ok(suggestions) if !suggestions.is_empty() => {
                self.emitln(&self.theme.dim(&format!(" suggestions for “{query}”")));
                for suggestion in suggestions {
                    self.emitln(&format!(
                        " {} {}",
                        self.theme.dim("·"),
                        self.theme.accent(&suggestion)
                    ));
                }
            }
            Ok(_) => self.tip("no suggestions"),
            Err(err) => self.error(&err.to_string()),
        }
        Ok(())
    }

    /// The playlists page: pick a playlist, Enter loads and plays it.
    async fn playlists_page(&mut self) -> Result<()> {
        self.next_page = None;
        if !self.require_auth("playlists") {
            return Ok(());
        }
        let mut spinner = self.spinner("loading your playlists");
        let result = self.client.me_playlists(50).await;
        spinner.stop();
        let playlists = match result {
            Ok(playlists) => playlists,
            Err(err) => {
                self.error(&err.to_string());
                return Ok(());
            }
        };
        if playlists.is_empty() {
            self.emit_playlists("your playlists", &[]);
            self.tip("make one on soundcloud.com and it shows up here");
            return Ok(());
        }
        if !self.interactive {
            self.playlists = playlists;
            self.kind = ListKind::Playlists;
            self.title = "your playlists".into();
            self.print_playlists();
            return Ok(());
        }
        let mut selected = 0usize;
        let mut chosen: Option<usize> = None;
        {
            let Some(ui) = self.ui.clone() else {
                return Ok(());
            };
            let mut page = ui::Page::open(&ui);
            let mut tick: u64 = 0;
            loop {
                let width = term_width();
                let (block, _) = playlists_view(&self.theme, &playlists, selected, width, tick);
                page.show(block);
                tick = tick.wrapping_add(1);
                let Some(key) = page.next_key(&mut selected).await else {
                    continue;
                };
                // A click can name a row of a frame drawn before the list changed.
                selected = selected.min(playlists.len().saturating_sub(1));
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(playlists.len() - 1),
                    KeyCode::Enter => {
                        chosen = Some(selected);
                        break;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('c') if ctrl => break,
                    _ => {}
                }
            }
        }
        if let Some(index) = chosen {
            let playlist = playlists[index].clone();
            let mut spinner = self.spinner("loading playlist");
            let result = self.client.playlist(playlist.id).await;
            spinner.stop();
            match result {
                Ok(full) => {
                    crate::session::remember_playlist(&full);
                    let tracks: Vec<Track> = classify_entries(full.tracks)
                        .into_iter()
                        .filter(|entry| entry.skip.is_none())
                        .map(|entry| entry.track)
                        .collect();
                    if tracks.is_empty() {
                        self.tip("that playlist has no playable tracks");
                    } else {
                        let id = tracks[0].id;
                        self.playback
                            .send(PlaybackCmd::SetQueue { tracks, start: 0 });
                        self.wait_for_track(id).await;
                        self.print_status();
                    }
                }
                Err(err) => self.error(&err.to_string()),
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ rendering

    fn print_entries(&mut self) {
        if self.entries.is_empty() {
            self.tip("no results");
            return;
        }
        let rows: Vec<TrackRow> = self
            .entries
            .iter()
            .map(|entry| TrackRow {
                track: entry.track.clone(),
                skip: entry.skip,
            })
            .collect();
        if self.ui.is_some() {
            // Re-rendered on resize and when the playing track changes (the
            // ▶ marker follows playback); a click plays the row.
            let list = Arc::new(ui::TrackList {
                title: self.title.clone(),
                entries: self.entries.clone(),
            });
            let title = self.title.clone();
            let item =
                ui::Item::dynamic(move |ctx| track_table(&ctx.theme, &title, &rows, ctx.current))
                    .on_click(move |id| {
                        Some(ui::Action::Play {
                            list: Arc::clone(&list),
                            index: id as usize,
                        })
                    });
            self.ui_push(item);
            return;
        }
        let current = self
            .playback
            .snapshot()
            .now_playing
            .as_ref()
            .map(|track| track.id);
        self.emit(&track_table(&self.theme, &self.title, &rows, current));
    }

    fn print_playlists(&mut self) {
        // An empty list still gets its (empty) box.
        let title = self.title.clone();
        self.emit_playlists(&title, &self.playlists);
    }

    /// A playlist table whose rows open the playlist when clicked.
    fn emit_playlists(&self, title: &str, playlists: &[Playlist]) {
        if self.ui.is_some() {
            let targets: Vec<(u64, String)> = playlists
                .iter()
                .map(|playlist| (playlist.id, playlist.title.clone()))
                .collect();
            let (title, playlists) = (title.to_string(), playlists.to_vec());
            let item = ui::Item::dynamic(move |ctx| playlist_table(&ctx.theme, &title, &playlists))
                .on_click(move |id| {
                    targets
                        .get(id as usize)
                        .map(|(id, title)| ui::Action::OpenPlaylist {
                            id: *id,
                            title: title.clone(),
                        })
                });
            self.ui_push(item);
        } else {
            self.emit(&playlist_table(&self.theme, title, playlists));
        }
    }

    fn print_status(&self) {
        let snapshot = self.playback.snapshot();
        if self.ui.is_some() {
            // The player bar already shows live position: one-line playback
            // receipts (vol, pause, seek…) pop up as a toast, not list lines.
            self.note(plain_status_brief(&snapshot));
            return;
        }
        self.emitln(&status_line(&self.theme, &snapshot));
        for note in snapshot.skipped.iter().rev().take(3).rev() {
            self.emitln(&format!(
                "{} {}",
                self.theme.dim("·"),
                self.theme.dim(&format!("{} — {}", note.title, note.reason))
            ));
        }
    }

    /// A tip under a clickable list: leads with the mouse in the UI.
    /// The how-to line under a track list: piped mode only (the interactive
    /// screen is clickable and keeps instructions off it).
    fn list_tip(&self, message: &str) {
        self.hint(message);
    }

    /// A how-to hint ("`open <n>` to load a playlist"): printed in the piped
    /// shell, left out of the interactive screen, where every row is
    /// clickable and `help` lists the commands.
    fn hint(&self, message: &str) {
        if self.ui.is_none() {
            self.tip(message);
        }
    }

    fn tip(&self, message: &str) {
        // Short tips belong on the toast row in the UI so they don't pile up
        // lines under the list (and `reply` handles one-line confirmations).
        if self.ui.is_some() {
            self.note(message);
            return;
        }
        self.emitln(&format!(
            "{} {}",
            self.theme.dim("·"),
            self.theme.dim(message)
        ));
    }

    /// Several rows match the words: list them so the user can be more
    /// specific, instead of guessing which one to play. Each row plays when
    /// clicked.
    fn print_matches(&self, arg: &str, indices: &[usize]) {
        self.tip(&format!(
            "{} tracks match “{arg}” — add more words or click one:",
            indices.len()
        ));
        let list = Arc::new(ui::TrackList {
            title: self.title.clone(),
            entries: self.entries.clone(),
        });
        for &index in indices {
            let entry = &self.entries[index];
            self.emit_click(
                &format!(
                    "{} {}",
                    self.theme.dim("·"),
                    self.theme
                        .dim(&format!("{} — {}", entry.track.title, entry.track.artist()))
                ),
                ui::Action::Play {
                    list: Arc::clone(&list),
                    index,
                },
            );
        }
    }

    fn success(&self, message: &str) {
        if self.ui.is_some() {
            self.note(format!("✓ {message}"));
            return;
        }
        self.emitln(&format!("{} {}", self.theme.ok("✓"), message));
    }

    fn error(&self, message: &str) {
        if self.ui.is_some() {
            self.note(format!("✗ {message}"));
            return;
        }
        self.emitln(&format!("{} {}", self.theme.error("✗"), message));
    }

    fn unknown(&self, command: &str) {
        self.error(&format!("unknown command `{command}`"));
        self.tip("type `help` for the command list");
    }

    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(240)).await;
    }

    /// mpv/FairPlay take a moment to start; wait for the requested track
    /// instead of printing a stale "nothing playing" line.
    async fn wait_for_track(&self, track_id: u64) {
        let _spinner = self.spinner("starting playback");
        // Up to ~8s: a cold stream URL plus mpv's buffering is often > 3s.
        // Stops early once it plays, the engine reports a problem, or the
        // queue moved past the track (it was skipped).
        let mut seen = false;
        for _ in 0..80 {
            let snapshot = self.playback.snapshot();
            let current = snapshot.now_playing.as_ref().map(|track| track.id);
            if current == Some(track_id) {
                seen = true;
                if snapshot.duration > 0.0 && snapshot.playing && !snapshot.paused {
                    break;
                }
            } else if seen || engine_problem(&snapshot).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    async fn wait_for_change(&self, previous: Option<u64>) {
        for _ in 0..25 {
            let current = self
                .playback
                .snapshot()
                .now_playing
                .as_ref()
                .map(|track| track.id);
            if current != previous {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(180)).await;
    }

    fn require_auth(&self, feature: &str) -> bool {
        if self.auth.is_some() {
            return true;
        }
        // A locked feature is a prompt, not an error: the core app works free.
        self.emitln(&format!(
            "{} {}",
            self.theme.accent("🔒"),
            self.theme
                .bold(&format!("{feature} unlocks when you sign in"))
        ));
        self.tip("`login` for your likes, playlists & personalized home · `account` for tiers");
        false
    }

    /// The client found the saved session token dead (SoundCloud only
    /// answered without it) and dropped it: say so once, and treat the user
    /// as signed out so signed-in commands ask for `login` instead of
    /// failing one by one. The token file is kept; `login` replaces it.
    fn check_session(&mut self) {
        if self.auth.is_some() && self.client.session_expired() {
            self.auth = None;
            if let Some(ui) = &self.ui {
                ui::set_account(ui, None);
            }
            self.error("your SoundCloud sign-in has expired — `/login` to sign in again");
            self.tip("search, trending, explore and playback keep working signed out");
        }
    }

    fn reload_auth(&mut self) {
        self.auth = auth::read_auth();
        self.client
            .set_auth_token(self.auth.as_ref().map(|auth| auth.access_token.clone()));
        if let Some(ui) = &self.ui {
            ui::set_account(ui, self.account_name());
        }
    }

    /// The signed-in handle for headers (`None` when signed out): the
    /// profile link's permalink, or the display name for older logins.
    fn account_name(&self) -> Option<String> {
        let auth = self.auth.as_ref()?;
        auth.permalink.clone().or_else(|| auth.username.clone())
    }

    fn current_track(&self) -> Option<Track> {
        self.playback.snapshot().now_playing.or_else(|| {
            self.last_selected
                .and_then(|index| self.entries.get(index).map(|entry| entry.track.clone()))
        })
    }

    fn parse_index(&self, arg: &str, len: usize) -> Option<usize> {
        let number: usize = match arg.trim().parse() {
            Ok(number) => number,
            Err(_) => {
                self.error("expected a number from the list");
                return None;
            }
        };
        if number == 0 || number > len {
            self.error(&format!("no entry {number} — the list has {len}"));
            return None;
        }
        Some(number - 1)
    }
}

// ---------------------------------------------------------------- rendering

/// The block letters of "soundcli" (ANSI-shadow style), one 6-row array each.
const LOGO_LETTERS: [[&str; 6]; 8] = [
    // s
    [
        "███████╗",
        "██╔════╝",
        "███████╗",
        "╚════██║",
        "███████║",
        "╚══════╝",
    ],
    // o
    [
        " ██████╗ ",
        "██╔═══██╗",
        "██║   ██║",
        "██║   ██║",
        "╚██████╔╝",
        " ╚═════╝ ",
    ],
    // u
    [
        "██╗   ██╗",
        "██║   ██║",
        "██║   ██║",
        "██║   ██║",
        "╚██████╔╝",
        " ╚═════╝ ",
    ],
    // n
    [
        "███╗   ██╗",
        "████╗  ██║",
        "██╔██╗ ██║",
        "██║╚██╗██║",
        "██║ ╚████║",
        "╚═╝  ╚═══╝",
    ],
    // d
    [
        "██████╗ ",
        "██╔══██╗",
        "██║  ██║",
        "██║  ██║",
        "██████╔╝",
        "╚═════╝ ",
    ],
    // c
    [
        " ██████╗",
        "██╔════╝",
        "██║     ",
        "██║     ",
        "╚██████╗",
        " ╚═════╝",
    ],
    // l
    [
        "██╗     ",
        "██║     ",
        "██║     ",
        "██║     ",
        "███████╗",
        "╚══════╝",
    ],
    // i
    ["██╗", "██║", "██║", "██║", "██║", "╚═╝"],
];

/// Assemble a 6-row block logo from a slice of letter indices (space-separated).
fn logo_from(indices: &[usize]) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new(); 6];
    for (li, &idx) in indices.iter().enumerate() {
        let letter = &LOGO_LETTERS[idx];
        for (row, part) in letter.iter().enumerate() {
            if li > 0 {
                lines[row].push(' ');
            }
            lines[row].push_str(part);
        }
    }
    lines
}

/// Full "soundcli" logo (6 rows).
fn soundcli_logo() -> [String; 6] {
    let v = logo_from(&[0, 1, 2, 3, 4, 5, 6, 7]);
    [
        v[0].clone(),
        v[1].clone(),
        v[2].clone(),
        v[3].clone(),
        v[4].clone(),
        v[5].clone(),
    ]
}

/// The banner's meta + rule lines (everything below the logo).
fn banner_footer(theme: &Theme, auth: Option<&AuthToken>) -> String {
    // One meta line instead of two: every line saved here is a line of
    // music that stays on screen below the logo. Use the terminal's real
    // width (not the table width clamp) so a narrow window never wraps the
    // footer and pushes the banner into the content area.
    let width = tui::terminal_size().0 as usize;
    let session = match auth {
        Some(auth) => match &auth.username {
            Some(username) => format!(" · @{username}"),
            None => " · signed in".into(),
        },
        None => " · `login` to sign in".into(),
    };
    let meta = truncate(
        &format!(
            "soundcloud, in your terminal · v{}{session}",
            env!("CARGO_PKG_VERSION")
        ),
        width.saturating_sub(3),
    );
    let mut out = String::new();
    let _ = writeln!(out, "  {}", theme.dim(&meta));
    // Leave the last column empty: some terminals wrap when the final column
    // is written, which would add an extra blank banner row.
    let _ = writeln!(out, "{}", theme.dim(&"─".repeat(width.saturating_sub(1))));
    out
}

#[allow(dead_code)] // static banner used by tests / callers outside the pinned layout
fn banner(theme: &Theme, auth: Option<&AuthToken>) -> String {
    let mut out = String::new();
    out.push('\n');
    for line in soundcli_logo() {
        let _ = writeln!(out, "{}", theme.accent(&line));
    }
    out.push_str(&banner_footer(theme, auth));
    out
}

/// Watch an active `/play <song>` radio and enqueue more related tracks as the
/// queue runs low, until the queue is replaced. Sleeping when the user turned
/// the auto-radio setting off.
fn spawn_radio_monitor(
    playback: PlaybackHandle,
    client: Client,
    radio: SharedRadio,
    enabled: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            // The user disabled auto-extension: leave any existing radio
            // alone but stop growing it.
            if !enabled.load(Ordering::Relaxed) {
                continue;
            }
            let snapshot = playback.snapshot();
            let state = {
                let guard = radio.lock().ok();
                guard
                    .as_ref()
                    .and_then(|g| g.as_ref().map(|s| (s.seed.clone(), s.ids.clone())))
            };
            let Some((seed, known)) = state else {
                continue;
            };
            // The queue was replaced: stop extending.
            if snapshot.queue.is_empty() || !snapshot.queue.iter().any(|t| t.id == seed.id) {
                if let Ok(mut guard) = radio.lock() {
                    *guard = None;
                }
                continue;
            }
            let near_end = snapshot
                .queue_index
                .map(|i| i + 3 >= snapshot.queue.len())
                .unwrap_or(false);
            if !near_end {
                continue;
            }
            let mut fresh: Vec<Track> = Vec::new();
            let mut seen = known;
            if let Ok(related) = client.related_tracks(seed.id, 20).await {
                for track in related {
                    if seen.insert(track.id) {
                        fresh.push(track);
                    }
                }
            }
            if fresh.len() < 5 {
                let artist = seed.artist().to_string();
                if !artist.is_empty()
                    && artist != "unknown artist"
                    && let Ok(results) = client.search_tracks(&artist, 15).await
                {
                    for entry in classify_entries(results.collection) {
                        if entry.skip.is_none() && seen.insert(entry.track.id) {
                            fresh.push(entry.track);
                        }
                    }
                }
            }
            if fresh.is_empty() {
                continue;
            }
            fresh.truncate(15);
            if let Ok(mut guard) = radio.lock()
                && let Some(state) = guard.as_mut()
            {
                for track in &fresh {
                    state.ids.insert(track.id);
                }
            }
            for track in fresh {
                playback.send(PlaybackCmd::Enqueue(Box::new(track)));
            }
        }
    })
}

/// The account/tier overview: what's free, what a free sign-in unlocks, and
/// what needs Pro. Pure so it is unit-testable.
fn account_view(theme: &Theme, auth: Option<&AuthToken>) -> String {
    let free =
        "search · trending · play · queue modes · live view · album art · themes · resume/history";
    let personal = "your likes · your playlists · personalized home";
    let mut out = String::new();
    match auth {
        None => {
            let _ = writeln!(out, "{}", theme.accent_bold(" anonymous"));
            let _ = writeln!(out, " {} {}", theme.ok("✓"), free);
            let _ = writeln!(
                out,
                " {} {}",
                theme.dim("🔒"),
                theme.dim(&format!("sign in to unlock: {personal}"))
            );
            let _ = writeln!(
                out,
                "{}",
                theme.dim(" `login` to sign in · like/playlist editing needs Pro")
            );
        }
        Some(auth) => {
            let name = auth.username.as_deref().unwrap_or("you");
            let _ = writeln!(
                out,
                "{} {}",
                theme.accent_bold(&format!(" @{name}")),
                theme.dim("· signed in")
            );
            let _ = writeln!(out, " {} {}", theme.ok("✓"), free);
            let _ = writeln!(out, " {} {}", theme.ok("✓"), personal);
            let _ = writeln!(
                out,
                " {} {}",
                theme.dim("🔒"),
                theme.dim("like/playlist editing — needs Pro")
            );
        }
    }
    out
}

#[cfg(test)]
fn help_text(theme: &Theme) -> String {
    help_text_with_hits(theme).0
}

/// What clicking a help row puts in the prompt: `/word ` (with a space when
/// the command takes arguments). `@user albums` inserts `/albums `.
fn help_insert(template: &str) -> String {
    // "help / ?" lists aliases: the first spelling is the command.
    let template = template.split(" / ").next().unwrap_or(template);
    let mut words = template.split_whitespace();
    let mut word = words.next().unwrap_or_default();
    if word.starts_with('@') {
        word = words.next().unwrap_or_default();
    }
    let word = word
        .split('|')
        .next()
        .unwrap_or(word)
        .trim_matches(|c: char| !c.is_alphanumeric());
    let takes_args = template.contains('<') || template.contains('[');
    format!("/{word}{}", if takes_args { " " } else { "" })
}

/// The help text, plus the prompt text for each row (indexed by hit id).
fn help_text_with_hits(theme: &Theme) -> (String, Vec<String>) {
    let mut out = String::new();
    let inserts = std::cell::RefCell::new(Vec::<String>::new());
    let row = |out: &mut String, command: &str, description: &str| {
        let mut inserts = inserts.borrow_mut();
        // Pad the plain text: `{:<22}` on the colored string counts the
        // escape codes and never pads.
        let line = format!(
            "  {} {}",
            theme.accent(&format!(
                "{command}{}",
                " ".repeat(22usize.saturating_sub(display_width(command)))
            )),
            theme.dim(description)
        );
        let _ = writeln!(out, "{}", tui::hit(inserts.len() as u32, &line));
        inserts.push(help_insert(command));
    };

    let section = |out: &mut String, title: &str| {
        let _ = writeln!(out, "{}", theme.accent_bold(&format!(" {title}")));
    };

    section(&mut out, "BROWSE");
    row(&mut out, "search <query>", "find tracks");
    row(
        &mut out,
        "find <kind> <query>",
        "albums, playlists, users, or all at once",
    );
    row(
        &mut out,
        "home · explore",
        "your mix · SoundCloud's editorial rows",
    );
    row(&mut out, "likes · trending", "your likes · what's hot");
    row(
        &mut out,
        "genres · mix",
        "genre rows · Your Mix, Daily Drops, stations",
    );
    row(&mut out, "playlists", "your playlists");
    row(&mut out, "stream", "new from people you follow");
    row(
        &mut out,
        "profile [@user]",
        "tracks, playlists, likes, history",
    );
    let _ = writeln!(out);

    section(&mut out, "PLAYBACK");
    row(
        &mut out,
        "play <song|n|url>",
        "a song starts a similar-tracks radio",
    );
    row(&mut out, "pause · resume", "stop and continue");
    row(&mut out, "next · prev", "move through the queue");
    row(
        &mut out,
        "shuffle · repeat",
        "random order · repeat off, all or one",
    );
    row(&mut out, "seek · vol", "e.g. seek 1:12 · vol 50");
    row(
        &mut out,
        "enqueue <song>",
        "add to the queue (playnext: right after this one)",
    );
    row(
        &mut out,
        "queue · history",
        "the play queue · recently played",
    );
    row(&mut out, "restore", "pick up your last session");
    row(&mut out, "live", "the now-playing view");
    row(&mut out, "info · comments", "about the current track");
    row(
        &mut out,
        "alt · web",
        "other uploads of it · open it in your browser",
    );
    let _ = writeln!(out);

    section(&mut out, "ACCOUNT");
    row(&mut out, "login · logout", "sign in with your browser");
    row(&mut out, "account", "free vs signed-in vs Pro");
    row(
        &mut out,
        "settings · themes",
        "player bar, mouse, suggestions… · colors",
    );
    row(&mut out, "clear · quit", "clear the screen · leave");
    (out, inserts.into_inner())
}

/// The built-in theme names, in preset order.
fn theme_names() -> Vec<&'static str> {
    PRESETS.iter().map(|preset| preset.name).collect()
}

/// One line per built-in theme: the name painted in its own accent, a short
/// blurb, and a marker on the active theme. Pure so it is unit-testable.
fn theme_list(theme: &Theme) -> String {
    let mut out = String::new();
    let blurb_w = PRESETS
        .iter()
        .map(|preset| display_width(preset.blurb))
        .max()
        .unwrap_or(0);
    for (index, preset) in PRESETS.iter().enumerate() {
        let marker = if preset.name == theme.name {
            "●"
        } else {
            " "
        };
        let name = format!("{:<12}", preset.name);
        // Same five-block palette swatch as the interactive picker, so
        // `theme` (no args) shows what each preset looks like too.
        let swatch = format!(
            "{}{}{}{}{}",
            theme.paint("██", preset.accent),
            theme.paint("██", preset.muted),
            theme.paint("██", preset.ok),
            theme.paint("██", preset.error),
            theme.paint("██", preset.dim),
        );
        let line = format!(
            " {} {} {} {}",
            theme.paint(marker, preset.accent),
            theme.paint(&name, preset.accent),
            theme.dim(&pad(preset.blurb, blurb_w)),
            swatch,
        );
        let _ = writeln!(out, "{}", tui::hit(index as u32, &line));
    }
    out
}

/// Title/artist column widths shared by every track listing. Unnumbered
/// (home) rows reclaim the two columns the row number would take.
fn column_widths(width: usize, numbered: bool) -> (usize, usize) {
    let inner = width.saturating_sub(2);
    let overhead = if numbered { 16 } else { 14 };
    let artist_width = 22.min(inner.saturating_sub(overhead) / 3).max(8);
    let title_width = inner.saturating_sub(overhead + artist_width).max(8);
    (title_width, artist_width)
}

fn row_marker(row: &TrackRow, current: Option<u64>, bullet: &'static str) -> &'static str {
    if current == Some(row.track.id) {
        "▶"
    } else if row.skip.is_some() {
        "⊘"
    } else {
        bullet
    }
}

/// One framed track row. `Some(index)` prints a row number (zero-based,
/// shown as `index + 1`); `None` prints a dash bullet instead — home panels
/// are played by title words, not by number.
fn track_row_line(
    theme: &Theme,
    index: Option<usize>,
    row: &TrackRow,
    title_width: usize,
    artist_width: usize,
    current: Option<u64>,
) -> String {
    let marker = row_marker(row, current, if index.is_some() { " " } else { BULLET });
    let lead = match index {
        Some(index) => format!(" {}{:>2}  ", marker, index + 1),
        None => format!(" {}  ", marker),
    };
    let text = format!(
        "{}  {}",
        pad(&row.track.title, title_width),
        pad(row.track.artist(), artist_width)
    );
    let time = format!("{:>5}", row.track.duration_label());
    // Playing row: whole line in the accent. Skipped: all dim. Otherwise the
    // time is dimmed so the title/artist read first.
    let body = if current == Some(row.track.id) {
        theme.accent_bold(&format!("{lead}{text}  {time} "))
    } else if row.skip.is_some() {
        theme.dim(&format!("{lead}{text}  {time} "))
    } else {
        format!("{lead}{text}  {} ", theme.dim(&time))
    };
    format!("{}{}{}\n", theme.dim("│"), body, theme.dim("│"))
}

/// Half-width panel row: one combined "title — artist" text column so more
/// text fits. The time column is dropped on narrow panels.
fn track_row_compact(
    theme: &Theme,
    index: Option<usize>,
    row: &TrackRow,
    width: usize,
    current: Option<u64>,
) -> String {
    let inner = width.saturating_sub(2);
    let with_time = width >= 40;
    // A compact play/like suffix, only when the row is wide enough to spare it.
    let stats = if width >= 64 {
        let mut parts: Vec<String> = Vec::new();
        if let Some(plays) = row.track.playback_count {
            parts.push(format!("▶{}", fmt_count(plays)));
        }
        if let Some(likes) = row.track.likes_count {
            parts.push(format!("♥{}", fmt_count(likes)));
        }
        parts.join(" ")
    } else {
        String::new()
    };
    let stats_w = if stats.is_empty() {
        0
    } else {
        display_width(&stats) + 2
    };
    let overhead = match (with_time, index.is_some()) {
        (true, true) => 14,
        (true, false) => 12,
        (false, true) => 7,
        (false, false) => 5,
    } + stats_w;
    let text_width = inner.saturating_sub(overhead).max(8);
    let text = pad(
        &format!("{} — {}", row.track.title, row.track.artist()),
        text_width,
    );
    let marker = row_marker(row, current, if index.is_some() { " " } else { BULLET });
    let lead = match index {
        Some(index) => format!(" {}{:>2}  ", marker, index + 1),
        None => format!(" {}  ", marker),
    };
    let time = format!("{:>5}", row.track.duration_label());
    let stats_tail = if stats.is_empty() {
        String::new()
    } else {
        format!("  {stats}")
    };
    let body = if current == Some(row.track.id) {
        let tail = if with_time {
            format!("{stats_tail}  {time} ")
        } else {
            " ".into()
        };
        theme.accent_bold(&format!("{lead}{text}{tail}"))
    } else if row.skip.is_some() {
        let tail = if with_time {
            format!("{stats_tail}  {time} ")
        } else {
            " ".into()
        };
        theme.dim(&format!("{lead}{text}{tail}"))
    } else if with_time {
        format!(
            "{lead}{text}{}  {} ",
            theme.dim(&stats_tail),
            theme.dim(&time)
        )
    } else {
        format!("{lead}{text} ")
    };
    format!("{}{}{}\n", theme.dim("│"), body, theme.dim("│"))
}

fn track_table(theme: &Theme, title: &str, rows: &[TrackRow], current: Option<u64>) -> String {
    let width = term_width();
    let (title_width, artist_width) = column_widths(width, true);

    let mut out = String::new();
    out.push_str(&table_top(theme, title, width, None));
    let header = format!(
        " {}{:>2}  {}  {}  {:>5} ",
        " ",
        "#",
        pad("TITLE", title_width),
        pad("ARTIST", artist_width),
        "TIME"
    );
    let _ = writeln!(
        out,
        "{}{}{}",
        theme.dim("│"),
        theme.dim(&header),
        theme.dim("│")
    );
    out.push_str(&table_rule(theme, width));

    for (index, row) in rows.iter().enumerate() {
        out.push_str(&tui::hit_line(
            index as u32,
            &track_row_line(theme, Some(index), row, title_width, artist_width, current),
        ));
    }

    out.push_str(&table_bottom(theme, width));
    let marked = rows.iter().filter(|row| row.skip.is_some()).count();
    let summary = if marked > 0 {
        format!("{} tracks · {marked} marked", rows.len())
    } else {
        format!("{} tracks", rows.len())
    };
    let _ = writeln!(out, "{}", theme.dim(&summary));
    out
}

/// One panel of the home page. Panels hold distinct songs (duplicates
/// across sections are dropped) and are played by title words, not numbers.
#[derive(Clone)]
struct HomeSection {
    icon: &'static str,
    title: String,
    rows: Vec<TrackRow>,
}

/// A compact "recent playlists" block for the landing page. Informational:
/// playlists are opened from the `playlists` page (`open <n>`), so this block
/// has no row numbers that would be mistaken for `play` targets.
fn recent_playlists_view(
    theme: &Theme,
    recent: &[crate::session::RecentPlaylist],
    width: usize,
    max_rows: usize,
) -> String {
    if max_rows == 0 {
        // Not enough vertical room on this terminal: hide the block entirely
        // (including the empty-state line) rather than pushing the home
        // panels off screen.
        return String::new();
    }
    let inner = width.saturating_sub(2);
    if recent.is_empty() {
        // The box is drawn even when empty, so the home layout keeps its
        // shape and the empty state reads as part of it.
        return empty_box(
            theme,
            "recent playlists",
            "no playlists yet — open one and it'll show up here",
            width,
        );
    }
    let shown = recent.len().min(max_rows).min(5);
    let mut out = table_top(theme, "recent playlists", width, None);
    for (index, entry) in recent.iter().take(shown).enumerate() {
        let mut meta = format!("{} tracks", entry.track_count);
        if !entry.owner.is_empty() {
            meta.push_str(&format!(" · {}", entry.owner));
        }
        // Keep at least a few title columns: reserve 15 columns for the
        // separators/padding, then fit the meta text into the rest.
        let meta = truncate(&meta, inner.saturating_sub(15));
        let title_width = inner.saturating_sub(display_width(&meta) + 7).max(1);
        let title = pad(&truncate(&entry.title, title_width), title_width);
        let plain = format!(" ·  {title}  {meta}");
        let colored = format!(" {}  {}  {}", theme.dim("·"), title, theme.dim(&meta));
        let _ = writeln!(
            out,
            "{}",
            tui::hit(
                HOME_RECENT_HIT + index as u32,
                &frame_line(theme, &colored, display_width(&plain), inner)
            )
        );
    }
    if recent.len() > shown {
        let plain = format!("· {} more — `playlists`", recent.len() - shown);
        let _ = writeln!(
            out,
            "{}",
            frame_line(theme, &theme.dim(&plain), display_width(&plain), inner)
        );
    }
    out.push_str(&table_bottom(theme, width));
    out
}

/// The landing page: framed panels, two per row. An odd last panel (the
/// fresh-finds pick when signed in) spans the full width. No column headers
/// or footers — short enough to keep the logo on screen.
fn home_view(
    theme: &Theme,
    sections: &[HomeSection],
    current: Option<u64>,
    tick: Option<u64>,
) -> String {
    let width = term_width();
    let half = width.saturating_sub(1) / 2;

    let mut out = String::new();
    let mut chunks = sections.chunks(2).enumerate().peekable();
    while let Some((chunk_index, chunk)) = chunks.next() {
        let last = chunks.peek().is_none();
        let base = chunk_index as u32 * 2000;
        match chunk {
            [a, b] => {
                let left = panel_lines(theme, a, half, current, true, tick, base);
                let right = panel_lines(theme, b, half, current, true, tick, base + 1000);
                let blank = " ".repeat(half);
                for index in 0..left.len().max(right.len()) {
                    let l = left.get(index).unwrap_or(&blank);
                    let r = right.get(index).unwrap_or(&blank);
                    let _ = writeln!(out, "{l} {r}");
                }
            }
            [only] => {
                let full = last && sections.len() % 2 == 1;
                let panel_width = if full { width } else { half };
                for line in panel_lines(theme, only, panel_width, current, !full, tick, base) {
                    let _ = writeln!(out, "{line}");
                }
            }
            _ => unreachable!("chunks(2) yields one or two items"),
        }
    }
    out
}

/// One panel as lines without trailing newlines, each exactly `width`
/// columns. Compact panels merge title and artist into one text column.
/// Rows carry hit ids `base + row`; the title border `base + 999`.
fn panel_lines(
    theme: &Theme,
    section: &HomeSection,
    width: usize,
    current: Option<u64>,
    compact: bool,
    tick: Option<u64>,
    base: u32,
) -> Vec<String> {
    let title = format!(
        "{} {} · {}",
        section.icon,
        section.title,
        section.rows.len()
    );
    let mut lines = vec![tui::hit(
        base + HOME_TITLE_ROW,
        table_top(theme, &title, width, tick).trim_end_matches('\n'),
    )];
    let (title_width, artist_width) = column_widths(width, false);
    for (index, row) in section.rows.iter().enumerate() {
        let line = if compact {
            track_row_compact(theme, None, row, width, current)
        } else {
            track_row_line(theme, None, row, title_width, artist_width, current)
        };
        lines.push(tui::hit(base + index as u32, line.trim_end_matches('\n')));
    }
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    lines
}

/// Append a section, skipping tracks already shown earlier on the page.
fn push_section(
    sections: &mut Vec<HomeSection>,
    entries: &mut Vec<Entry>,
    seen: &mut std::collections::HashSet<u64>,
    icon: &'static str,
    title: &str,
    tracks: Vec<Track>,
) {
    let mut rows = Vec::new();
    for track in tracks {
        if !seen.insert(track.id) {
            continue;
        }
        let entry = classify_track(track);
        rows.push(TrackRow {
            track: entry.track.clone(),
            skip: entry.skip,
        });
        entries.push(entry);
    }
    if !rows.is_empty() {
        sections.push(HomeSection {
            icon,
            title: title.to_string(),
            rows,
        });
    }
}

/// The home page's "who you are" strip: `@handle  N likes · N followers`.
fn profile_strip(theme: &Theme, me: Option<&User>) -> String {
    let Some(me) = me else {
        return String::new();
    };
    let mut stats = Vec::new();
    if let Some(n) = me.likes_count {
        stats.push(format!("{n} likes"));
    }
    if let Some(n) = me.followers_count {
        stats.push(format!("{n} followers"));
    }
    if let Some(n) = me.track_count {
        stats.push(format!("{n} tracks"));
    }
    let handle = theme.accent_bold(&format!("@{}", me.username));
    if stats.is_empty() {
        format!("{}\n", tui::button(HOME_PROFILE_HIT, &handle))
    } else {
        format!(
            "{} {}\n",
            tui::button(HOME_PROFILE_HIT, &handle),
            theme.dim(&stats.join(" · "))
        )
    }
}

/// Hit ids on the home page: panel `s` row `r` is `s * 1000 + r`, its title
/// `s * 1000 + 999`; recent playlist `i` is `HOME_RECENT_HIT + i`.
const HOME_TITLE_ROW: u32 = 999;
const HOME_RECENT_HIT: u32 = 900_000;
const HOME_PROFILE_HIT: u32 = 899_000;

/// What a click on the home page does.
fn home_action(
    sections: &[HomeSection],
    recent: &[crate::session::RecentPlaylist],
    id: u32,
) -> Option<ui::Action> {
    if id == HOME_PROFILE_HIT {
        return Some(ui::Action::Run("profile".into()));
    }
    if id >= HOME_RECENT_HIT {
        let playlist = recent.get((id - HOME_RECENT_HIT) as usize)?;
        return Some(ui::Action::OpenPlaylist {
            id: playlist.id,
            title: playlist.title.clone(),
        });
    }
    let section = sections.get((id / 1000) as usize)?;
    let row = id % 1000;
    if row == HOME_TITLE_ROW {
        let command = match section.icon {
            ICON_LIKES => "likes".to_string(),
            ICON_RECENT => "history".to_string(),
            ICON_TRENDING => "trending".to_string(),
            ICON_STREAM => "stream".to_string(),
            _ => format!("search {}", section.title.strip_prefix("fresh finds · ")?),
        };
        return Some(ui::Action::Run(command));
    }
    if row as usize >= section.rows.len() {
        return None;
    }
    let entries = section
        .rows
        .iter()
        .map(|row| Entry {
            track: row.track.clone(),
            skip: row.skip,
        })
        .collect();
    Some(ui::Action::Play {
        list: Arc::new(ui::TrackList {
            title: section.title.clone(),
            entries,
        }),
        index: row as usize,
    })
}

/// Recently played tracks from the local session history (most recent first,
/// deduped by id), as minimal `Track`s for the home panel. No network needed.
fn history_tracks(limit: usize) -> Vec<Track> {
    let history = crate::session::load()
        .map(|session| session.history)
        .unwrap_or_default();
    history_to_tracks(&history, limit)
}

/// Pure core of [`history_tracks`]: dedupe by id (keeping the first/most recent
/// occurrence), preserve order, and cap at `limit`.
fn history_to_tracks(history: &[crate::session::HistoryEntry], limit: usize) -> Vec<Track> {
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in history {
        if !seen.insert(entry.id) {
            continue;
        }
        out.push(Track {
            id: entry.id,
            title: entry.title.clone(),
            user: Some(User {
                username: entry.artist.clone(),
                ..Default::default()
            }),
            duration: entry.duration,
            ..Default::default()
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Resolve minimal history tracks to full metadata (in parallel, order kept) so
/// they classify and play like any other track. Unresolvable ones are dropped.
async fn resolve_recent(client: &Client, tracks: Vec<Track>) -> Vec<Track> {
    let mut handles = Vec::new();
    for track in tracks {
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            if track.media.is_some() {
                Some(track)
            } else {
                client.track(track.id).await.ok()
            }
        }));
    }
    let mut out = Vec::new();
    for handle in handles {
        if let Ok(Some(track)) = handle.await {
            out.push(track);
        }
    }
    out
}

// ------------------------------------------------------------- search bar

/// Lines the recent-playlists block occupies when `shown` of `total` entries
/// are displayed: the empty-state line when there are none, hidden (0) when
/// the screen is too short, otherwise the frame plus a "+N more" line.
fn recent_block_lines(shown: usize, total: usize) -> usize {
    if shown == 0 {
        return 0;
    }
    if total == 0 {
        // The empty box: top border, the message, bottom border.
        return 3;
    }
    shown + 2 + usize::from(total > shown)
}

/// A titled box with one dim line inside: the empty state of a list, drawn
/// where the list would be.
fn empty_box(theme: &Theme, title: &str, message: &str, width: usize) -> String {
    let inner = width.saturating_sub(2);
    // `frame_line` adds the space after the border, so this lines up with the
    // `│ ·  title` rows of the other panels.
    let message = truncate(&format!("·  {message}"), inner.saturating_sub(1));
    let mut out = table_top(theme, title, width, None);
    let _ = writeln!(
        out,
        "{}",
        frame_line(theme, &theme.dim(&message), display_width(&message), inner)
    );
    out.push_str(&table_bottom(theme, width));
    out
}

/// What the home screen can show at a given terminal height: rows per track
/// panel and how many recent-playlist rows fit. The banner is now height-
/// scaled on wide windows, and the recent-playlists strip is new, so the
/// budget is derived from both rather than a hard-coded 18-line constant.
fn home_limits(height: usize, banner: usize, chunks: usize, recent: usize) -> (usize, usize) {
    // Banner + bottom bars + profile strip + tip line. Panel borders (2 per
    // chunk of two panels) are counted separately.
    let base = height.saturating_sub(banner + BOTTOM_BARS as usize + 2);
    let chunks = chunks.max(1);
    // Candidate recent-strip sizes, largest first. 0 hides the strip; when
    // there is no history, 1 is the empty "no playlists yet" box.
    let candidates: Vec<usize> = if recent == 0 {
        vec![1, 0]
    } else {
        (0..=recent.min(5)).rev().collect()
    };
    for shown in candidates {
        let lines = recent_block_lines(shown, recent);
        let budget = base.saturating_sub(lines);
        let rows = budget.saturating_sub(chunks * 2) / chunks;
        if rows >= 1 {
            return (rows.min(8), shown);
        }
    }
    (1, 0)
}

/// Trim each home panel to the rows that fit the current terminal.
fn trim_home_sections(sections: &[HomeSection], max_rows: usize) -> Vec<HomeSection> {
    sections
        .iter()
        .map(|section| {
            let mut trimmed = section.clone();
            trimmed.rows.truncate(max_rows.max(1));
            trimmed
        })
        .collect()
}

/// Rows of results/suggestions shown in the home search panel, sized so the
/// banner, the likes|trending row, a spacer line, the search panel (which has
/// an extra bar line), the tip and the prompt all fit the terminal.
fn search_rows_limit() -> usize {
    let height = tui::terminal_size().1 as usize;
    let recent = crate::session::recent_playlists().len();
    home_limits(height, banner_height() as usize, 2, recent).0
}

/// The live input line of the search panel: an accent `›` prompt, the query
/// (or a dim hint when empty) and a block cursor. Exactly `width` columns.
fn search_bar_line(theme: &Theme, query: &str, width: usize) -> String {
    let inner = width.saturating_sub(2);
    let cursor = "▏";
    let empty = query.is_empty();
    let raw = if empty { "search SoundCloud…" } else { query };
    let avail = inner.saturating_sub(3 + display_width(cursor));
    let text = truncate(raw, avail);
    let used = 3 + display_width(&text) + display_width(cursor);
    let pad = inner.saturating_sub(used);
    let body = if empty {
        format!(
            " {} {}{}{}",
            theme.accent("›"),
            theme.dim(&text),
            theme.accent(cursor),
            " ".repeat(pad)
        )
    } else {
        format!(
            " {} {}{}{}",
            theme.accent("›"),
            text,
            theme.accent(cursor),
            " ".repeat(pad)
        )
    };
    format!("{}{}{}\n", theme.dim("│"), body, theme.dim("│"))
}

/// A dim, full-width message line (e.g. "searching…" / "no results").
fn panel_message_line(theme: &Theme, message: &str, width: usize) -> String {
    let inner = width.saturating_sub(2);
    let message = truncate(message, inner.saturating_sub(1));
    let pad = inner.saturating_sub(1 + display_width(&message));
    let body = format!(" {}{}", theme.dim(&message), " ".repeat(pad));
    format!("{}{}{}\n", theme.dim("│"), body, theme.dim("│"))
}

/// The bottom home panel: a framed search box with a live bar and either a
/// status message or dash-bullet result rows. Returns the rendered panel and
/// its line count (used to redraw it in place).
fn search_panel(
    theme: &Theme,
    query: &str,
    rows: &[TrackRow],
    width: usize,
    current: Option<u64>,
    status: Option<&str>,
    tick: Option<u64>,
) -> (String, usize) {
    let (title_width, artist_width) = column_widths(width, false);
    let mut lines = vec![
        table_top(theme, &format!("{ICON_SEARCH} search"), width, tick)
            .trim_end_matches('\n')
            .to_string(),
        search_bar_line(theme, query, width)
            .trim_end_matches('\n')
            .to_string(),
    ];
    match status {
        Some(message) => lines.push(
            panel_message_line(theme, message, width)
                .trim_end_matches('\n')
                .to_string(),
        ),
        None => {
            for row in rows {
                lines.push(
                    track_row_line(theme, None, row, title_width, artist_width, current)
                        .trim_end_matches('\n')
                        .to_string(),
                );
            }
        }
    }
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// Cursor-aware text input for the bottom bar (byte index on a char boundary).
#[derive(Debug, Default)]
struct ChatInput {
    text: String,
    cursor: usize,
}

impl ChatInput {
    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
    fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }
    fn push(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }
    fn backspace(&mut self) {
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.remove(idx);
            self.cursor = idx;
        }
    }
    fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }
    fn left(&mut self) {
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }
    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }
    fn home(&mut self) {
        self.cursor = 0;
    }
    fn end(&mut self) {
        self.cursor = self.text.len();
    }
    fn kill_before(&mut self) {
        self.text.drain(..self.cursor);
        self.cursor = 0;
    }
    fn kill_after(&mut self) {
        self.text.truncate(self.cursor);
    }
    fn delete_word(&mut self) {
        let trimmed_len = self.text[..self.cursor].trim_end().len();
        let start = self.text[..trimmed_len]
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Insert pasted text at the cursor (newlines become spaces: the prompt
    /// is one line).
    fn insert_str(&mut self, text: &str) {
        let clean: String = text
            .chars()
            .map(|c| {
                if c == '\n' || c == '\r' || c == '\t' {
                    ' '
                } else {
                    c
                }
            })
            .filter(|c| !c.is_control())
            .collect();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }
}

/// Keep the tail of `text` within `width` columns (prefixing `…` when cut) so
/// the cursor near the end of a long line stays visible.
fn tail_fit(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    let budget = width.saturating_sub(1); // room for the ellipsis
    let mut out: Vec<char> = Vec::new();
    let mut used = 0;
    for c in text.chars().rev() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(c);
        used += w;
    }
    out.reverse();
    let mut s = String::from("…");
    s.extend(out);
    s
}

#[derive(Debug, PartialEq)]
enum ChatAction {
    Redraw,
    Submit(String),
    Quit,
    Ignore,
}

fn chat_key(input: &mut ChatInput, key: KeyEvent) -> ChatAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            input.clear();
            ChatAction::Redraw
        }
        KeyCode::Enter => {
            let trimmed = input.text.trim().to_string();
            input.clear();
            if trimmed.is_empty() {
                ChatAction::Redraw
            } else {
                ChatAction::Submit(trimmed)
            }
        }
        KeyCode::Backspace => {
            input.backspace();
            ChatAction::Redraw
        }
        KeyCode::Delete => {
            input.delete();
            ChatAction::Redraw
        }
        KeyCode::Left => {
            input.left();
            ChatAction::Redraw
        }
        KeyCode::Right => {
            input.right();
            ChatAction::Redraw
        }
        KeyCode::Home => {
            input.home();
            ChatAction::Redraw
        }
        KeyCode::End => {
            input.end();
            ChatAction::Redraw
        }
        KeyCode::Char('a') if ctrl => {
            input.home();
            ChatAction::Redraw
        }
        KeyCode::Char('e') if ctrl => {
            input.end();
            ChatAction::Redraw
        }
        KeyCode::Char('u') if ctrl => {
            input.kill_before();
            ChatAction::Redraw
        }
        KeyCode::Char('k') if ctrl => {
            input.kill_after();
            ChatAction::Redraw
        }
        KeyCode::Char('w') if ctrl => {
            input.delete_word();
            ChatAction::Redraw
        }
        // Raw mode swallows SIGINT, so Ctrl-C / Ctrl-D are handled as "quit".
        KeyCode::Char('c') if ctrl => ChatAction::Quit,
        KeyCode::Char('d') if ctrl => ChatAction::Quit,
        KeyCode::Char(c) if !ctrl => {
            input.push(c);
            ChatAction::Redraw
        }
        _ => ChatAction::Ignore,
    }
}

/// Rewrite `@handle [kind]` into a normal command: `@user` → `profile user`,
/// `@user followers` → `followers user`, etc. Returns `None` for non-`@` input.
/// Resolve a system playlist's permalink, falling back to its `permalink`
/// suffix when the API omitted the full URL.
fn system_playlist_url(playlist: &SystemPlaylist) -> String {
    playlist.permalink_url.clone().unwrap_or_else(|| {
        format!(
            "https://soundcloud.com/discover/sets/{}",
            playlist.permalink.as_deref().unwrap_or_default()
        )
    })
}

/// Parse api-v2 search filter tokens out of a query: `genre:techno`,
/// `duration:long`, `license:to_share`, `after:last_month` (aliases
/// `since:`/`created:`) and `sort:newest|hot|relevance`. Unknown tokens stay
/// in the query, so a title containing a colon is not mangled.
fn parse_search_filters(input: &str) -> Result<(String, SearchFilters)> {
    let mut filters = SearchFilters::default();
    let mut words: Vec<String> = Vec::new();
    for token in input.split_whitespace() {
        let Some((key, value)) = token.split_once(':') else {
            words.push(token.to_string());
            continue;
        };
        let key = key.to_ascii_lowercase();
        let known = matches!(
            key.as_str(),
            "genre"
                | "g"
                | "duration"
                | "len"
                | "license"
                | "lic"
                | "after"
                | "since"
                | "created"
                | "sort"
        );
        if !known {
            words.push(token.to_string());
            continue;
        }
        if value.is_empty() {
            return Err(eyre!("`{key}:` needs a value — e.g. `genre:techno`"));
        }
        match key.as_str() {
            "genre" | "g" => filters.genre = Some(value.to_string()),
            "duration" | "len" => {
                let value = match value.to_ascii_lowercase().as_str() {
                    "short" | "s" => "short",
                    "medium" | "mid" | "m" => "medium",
                    "long" | "l" => "long",
                    other => {
                        return Err(eyre!(
                            "duration must be short, medium or long — got `{other}`"
                        ));
                    }
                };
                filters.duration = Some(value.to_string());
            }
            "license" | "lic" => {
                let value = match value.to_ascii_lowercase().as_str() {
                    "share" | "to_share" => "to_share",
                    "modify" | "commercial" | "to_modify_commercially" => "to_modify_commercially",
                    other => {
                        return Err(eyre!("license must be share or modify — got `{other}`"));
                    }
                };
                filters.license = Some(value.to_string());
            }
            "after" | "since" | "created" => {
                let value = match value.to_ascii_lowercase().as_str() {
                    "day" | "last_day" => "last_day",
                    "week" | "last_week" => "last_week",
                    "month" | "last_month" => "last_month",
                    "year" | "last_year" => "last_year",
                    other => {
                        return Err(eyre!(
                            "after must be day, week, month or year — got `{other}`"
                        ));
                    }
                };
                filters.created_at = Some(value.to_string());
            }
            "sort" => {
                let value = match value.to_ascii_lowercase().as_str() {
                    "new" | "newest" | "created_at" => "created_at",
                    "hot" => "hot",
                    "relevance" | "rel" => "relevance",
                    other => {
                        return Err(eyre!(
                            "sort must be newest, hot or relevance — got `{other}`"
                        ));
                    }
                };
                filters.sort = Some(value.to_string());
            }
            _ => words.push(token.to_string()),
        }
    }
    Ok((words.join(" "), filters))
}

fn at_command(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix('@')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let handle = parts.next().unwrap_or("").trim();
    let kind = parts.next().unwrap_or("").trim().to_lowercase();
    if handle.is_empty() {
        return None;
    }
    Some(match kind.as_str() {
        "" | "profile" => format!("profile {handle}"),
        "likes" | "liked" => format!("likes {handle}"),
        "followers" => format!("followers {handle}"),
        "following" | "followings" => format!("following {handle}"),
        "tracks" => format!("tracks {handle}"),
        "top" | "popular" => format!("top {handle}"),
        "albums" | "album" => format!("albums {handle}"),
        "spotlight" | "pinned" => format!("spotlight {handle}"),
        _ => format!("profile {handle}"),
    })
}

/// Case-insensitive: every query word must appear in the title or artist.
fn track_matches(track: &Track, query: &str) -> bool {
    let hay = format!("{} {}", track.title, track.artist()).to_lowercase();
    let q = query.to_lowercase();
    q.split_whitespace().all(|word| hay.contains(word))
}

/// One row of the settings page snapshot. Pure/testable rendering input.
#[derive(Debug, Clone)]
enum SettingRow {
    /// An on/off toggle: "› [on ]  label".
    Toggle { label: String, on: bool },
    /// A numeric value: "› [ 50]  label" (the box matches the switch width).
    Value { label: String, value: usize },
}

impl SettingRow {
    fn label(&self) -> &str {
        match self {
            SettingRow::Toggle { label, .. } => label,
            SettingRow::Value { label, .. } => label,
        }
    }

    /// The left box text: `[on ]`/`[off]` for toggles, `[ 50]` for values.
    fn box_text(&self) -> String {
        match self {
            SettingRow::Toggle { on, .. } => {
                if *on {
                    "[on ]".to_string()
                } else {
                    "[off]".to_string()
                }
            }
            SettingRow::Value { value, .. } => format!("[{value:>3}]"),
        }
    }
}

/// The settings page: a framed list of toggles and values with the selected
/// row highlighted. Pure/testable; returns the block and its line count.
fn settings_view(
    theme: &Theme,
    rows: &[SettingRow],
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, "settings", width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    for (i, row) in rows.iter().enumerate() {
        let marker = if i == selected { "›" } else { " " };
        let switch = row.box_text();
        // "› [on ]  " is 9 columns; keep the label inside the frame.
        let label = truncate(row.label(), inner.saturating_sub(10));
        let plain = format!("{marker} {switch}  {label}");
        let len = display_width(&plain);
        let switch_c = match row {
            SettingRow::Toggle { on, .. } if *on => theme.ok(&switch),
            SettingRow::Value { .. } => theme.accent_bold(&switch),
            _ => theme.dim(&switch),
        };
        let label_c = if i == selected {
            theme.accent_bold(&label)
        } else {
            theme.dim(&label)
        };
        let marker_c = if i == selected {
            theme.accent(marker)
        } else {
            theme.dim(marker)
        };
        let colored = format!("{marker_c} {switch_c}  {label_c}");
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    // A theme shortcut row: Enter cycles to the next preset (live preview).
    let theme_row = rows.len();
    let marker = if selected == theme_row { "›" } else { " " };
    // "› Color theme: …  →" — cap the preset name so the row fits any width.
    let name = truncate(
        &format!("Color theme: {}", theme.name),
        inner.saturating_sub(6),
    );
    let plain = format!("{marker} {name}  →");
    let len = display_width(&plain);
    let colored = if selected == theme_row {
        theme.accent_bold(&plain)
    } else {
        theme.dim(&plain)
    };
    lines.push(tui::hit(
        theme_row as u32,
        &frame_line(theme, &colored, len, inner),
    ));
    let hint = "←/→ values · Esc back";
    let hint = truncate(hint, inner.saturating_sub(1));
    lines.push(frame_line(
        theme,
        &theme.dim(&hint),
        display_width(&hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// The themes page: a framed list of presets, the active one marked and the
/// selected row highlighted. Pure/testable.
/// Build the preview theme for a preset: same palette, but keep whether
/// color output is enabled (piped / --no-color).
fn preview_theme(index: usize, enabled: bool) -> Option<Theme> {
    PRESETS.get(index).and_then(|preset| {
        let mut theme = Theme::named(preset.name)?;
        theme.enabled = enabled;
        Some(theme)
    })
}

/// The theme picker. `theme` is the theme used to paint the frame (the live
/// preview when the selection is moving), `active` is the saved preset name so
/// its "(active)" tag stays put while previewing. Each row also carries a
/// five-block swatch in that preset's own colors.
fn themes_view(
    theme: &Theme,
    active: &str,
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, "themes", width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    // accent · muted · ok · error · dim, two columns each
    const SWATCH_WIDTH: usize = 10;
    let label_width = inner.saturating_sub(1 + 2 + 2 + SWATCH_WIDTH).max(12);
    for (i, preset) in PRESETS.iter().enumerate() {
        let marker = if i == selected { "›" } else { " " };
        let flag = if preset.name == active {
            " (active)"
        } else {
            ""
        };
        let text = truncate(
            &format!("{}{flag} — {}", preset.name, preset.blurb),
            label_width,
        );
        let padded = pad(&text, label_width);
        let plain = format!("{marker} {padded}  ");
        let line = if i == selected {
            theme.accent_bold(&plain)
        } else {
            theme.paint(&plain, preset.accent)
        };
        let swatch = format!(
            "{}{}{}{}{}",
            theme.paint("██", preset.accent),
            theme.paint("██", preset.muted),
            theme.paint("██", preset.ok),
            theme.paint("██", preset.error),
            theme.paint("██", preset.dim),
        );
        lines.push(tui::hit(
            i as u32,
            &frame_line(
                theme,
                &format!("{line}{swatch}"),
                display_width(&plain) + SWATCH_WIDTH,
                inner,
            ),
        ));
    }
    let hint = "↑/↓ preview · Esc cancel";
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// A framed, scrollable track list (history / queue pages) with the selected row
/// highlighted and the currently-playing track marked. Pure/testable.
#[allow(clippy::too_many_arguments)] // pure renderer; grouping wouldn't help
fn track_list_view(
    theme: &Theme,
    title: &str,
    tracks: &[Track],
    selected: usize,
    current: Option<u64>,
    width: usize,
    tick: u64,
    queue: bool,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, title, width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    let max_rows = 12usize;
    let start = if tracks.len() > max_rows {
        selected
            .saturating_sub(max_rows / 2)
            .min(tracks.len() - max_rows)
    } else {
        0
    };
    let end = (start + max_rows).min(tracks.len());
    for (offset, track) in tracks[start..end].iter().enumerate() {
        let i = start + offset;
        let marker = if i == selected { "›" } else { " " };
        let playing = if Some(track.id) == current {
            "▶ "
        } else {
            ""
        };
        let dur = track.duration_label();
        let dur_w = display_width(&dur);
        let text_w = inner.saturating_sub(5 + dur_w).max(8);
        let text = pad(
            &truncate(
                &format!("{playing}{} — {}", track.title, track.artist()),
                text_w,
            ),
            text_w,
        );
        let plain = format!("{marker} {text}  {dur}");
        let len = display_width(&plain);
        let colored = if i == selected {
            theme.accent_bold(&plain)
        } else if Some(track.id) == current {
            theme.accent(&plain)
        } else {
            theme.dim(&plain)
        };
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    let hint = if queue {
        "d remove · c clear · Esc back"
    } else {
        "Esc back"
    };
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// A framed, scrollable playlist picker. Pure/testable.
fn playlists_view(
    theme: &Theme,
    playlists: &[Playlist],
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, "playlists", width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    let max_rows = 12usize;
    let start = if playlists.len() > max_rows {
        selected
            .saturating_sub(max_rows / 2)
            .min(playlists.len() - max_rows)
    } else {
        0
    };
    let end = (start + max_rows).min(playlists.len());
    for (offset, playlist) in playlists[start..end].iter().enumerate() {
        let i = start + offset;
        let marker = if i == selected { "›" } else { " " };
        let count = playlist
            .track_count
            .map(|n| format!(" · {n} tracks"))
            .unwrap_or_default();
        let text = truncate(
            &format!("{}{count}", playlist.title),
            inner.saturating_sub(3),
        );
        let plain = format!("{marker} {text}");
        let len = display_width(&plain);
        let colored = if i == selected {
            theme.accent_bold(&plain)
        } else {
            theme.dim(&plain)
        };
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    let hint = "Esc back";
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// A framed, scrollable recently-played list (title — artist · how long ago).
/// Pure/testable.
fn history_view(
    theme: &Theme,
    history: &[crate::session::HistoryEntry],
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, "history", width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let max_rows = 12usize;
    let start = if history.len() > max_rows {
        selected
            .saturating_sub(max_rows / 2)
            .min(history.len() - max_rows)
    } else {
        0
    };
    let end = (start + max_rows).min(history.len());
    for (offset, entry) in history[start..end].iter().enumerate() {
        let i = start + offset;
        let marker = if i == selected { "›" } else { " " };
        let ago = fmt_ago(now.saturating_sub(entry.played_at));
        let ago_w = display_width(&ago);
        let text_w = inner.saturating_sub(5 + ago_w).max(8);
        let text = pad(
            &truncate(&format!("{} — {}", entry.title, entry.artist), text_w),
            text_w,
        );
        let plain = format!("{marker} {text}  {ago}");
        let len = display_width(&plain);
        let colored = if i == selected {
            theme.accent_bold(&plain)
        } else {
            theme.dim(&plain)
        };
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    let hint = "Esc back";
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// A SoundCloud-style profile: avatar + name/stats/plan header over the user's
/// popular tracks. Pure/testable.
/// Hit ids on the profile page; list rows use their item index.
const PROFILE_TAB_HIT: u32 = 50_000;
const PROFILE_FOLLOWERS_HIT: u32 = 60_000;
const PROFILE_FOLLOWING_HIT: u32 = 60_001;
const PROFILE_TAB_PREV: u32 = 60_002;
const PROFILE_TAB_NEXT: u32 = 60_003;

/// A loaded profile: the user, their tabs, and the pictures (pre-shrunk).
struct Profile {
    user: User,
    tabs: Vec<ProfileTabData>,
    avatar: Option<image::DynamicImage>,
    banner: Option<image::DynamicImage>,
}

impl Profile {
    fn has_art(&self) -> bool {
        self.avatar.is_some() || self.banner.is_some()
    }
}

/// One profile tab (popular, tracks, albums, playlists, likes, history).
struct ProfileTabData {
    label: &'static str,
    /// The real total when the profile reports one (lists are capped).
    count: Option<u64>,
    items: ProfileItems,
    /// Shown in the footer, e.g. where the history comes from.
    note: Option<&'static str>,
}

enum ProfileItems {
    Tracks(Vec<Track>),
    Playlists(Vec<Playlist>),
}

impl ProfileTabData {
    fn tracks(label: &'static str, count: Option<u64>, tracks: Vec<Track>) -> Self {
        Self {
            label,
            count,
            items: ProfileItems::Tracks(tracks),
            note: None,
        }
    }

    fn playlists(label: &'static str, count: Option<u64>, playlists: Vec<Playlist>) -> Self {
        Self {
            label,
            count,
            items: ProfileItems::Playlists(playlists),
            note: None,
        }
    }

    fn len(&self) -> usize {
        match &self.items {
            ProfileItems::Tracks(tracks) => tracks.len(),
            ProfileItems::Playlists(playlists) => playlists.len(),
        }
    }

    /// The number next to the tab label, if worth showing.
    fn shown_count(&self) -> Option<u64> {
        let count = self.count.unwrap_or(self.len() as u64);
        (count > 0 && self.label != "popular").then_some(count)
    }

    fn empty_message(&self) -> &'static str {
        match self.label {
            "popular" | "tracks" => "no public tracks yet",
            "albums" => "no albums yet",
            "playlists" => "no playlists yet",
            "likes" => "no public likes yet",
            "history" => "nothing played yet — play something and it shows up here",
            _ => "nothing here yet",
        }
    }
}

/// How the profile page splits the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProfileLayout {
    /// Banner height; 0 draws the text-only header.
    art_rows: usize,
    bio_rows: usize,
    list_rows: usize,
}

/// What the interactive page is showing.
struct ProfileView {
    tab: usize,
    selected: usize,
    layout: ProfileLayout,
    current: Option<u64>,
    tick: u64,
}

enum ProfileOutcome {
    Close,
    People { following: bool },
    Open { tab: usize, index: usize },
}

/// The banner is re-rendered only when one of these changes.
type BannerKey = (usize, usize, bool, &'static str);

/// Fit the page to the terminal: the page may use every row but the player
/// bar's and one transcript row. A big banner is the first thing to shrink
/// on short terminals, then the bio; the list keeps at least 5 rows.
fn profile_layout(height: usize, has_art: bool, bio: usize) -> ProfileLayout {
    let budget = height.saturating_sub(2);
    // Top border, stats, tabs + underline, footer, bottom border.
    let chrome = 6;
    let arts: &[usize] = if has_art { &[10, 8, 6, 0] } else { &[0] };
    for &art_rows in arts {
        // Without art the header is two text lines (name, handle).
        let head = if art_rows > 0 { art_rows } else { 2 };
        for bio_rows in (0..=bio).rev() {
            let list = budget.saturating_sub(chrome + head + bio_rows);
            if list >= 5 {
                return ProfileLayout {
                    art_rows,
                    bio_rows,
                    list_rows: list.min(12),
                };
            }
        }
    }
    ProfileLayout {
        art_rows: 0,
        bio_rows: 0,
        list_rows: budget.saturating_sub(8).max(1),
    }
}

/// The handle to look up from what was typed: drops `@`, and takes the
/// permalink out of a pasted profile link.
fn profile_handle(arg: &str) -> String {
    let arg = arg.trim().trim_start_matches('@').trim();
    if let Some((_, rest)) = arg.split_once("soundcloud.com/") {
        return rest.split(['/', '?', '#']).next().unwrap_or("").to_string();
    }
    arg.to_string()
}

/// Could this be the `soundcloud.com/<permalink>` part of a profile link?
fn is_permalink(handle: &str) -> bool {
    !handle.is_empty()
        && handle.len() <= 64
        && handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The best search hit for `handle`: the exact permalink, then the exact
/// display name, then SoundCloud's top result.
fn pick_user(users: Vec<User>, handle: &str) -> Option<User> {
    let by_permalink = users.iter().position(|user| {
        user.permalink
            .as_deref()
            .is_some_and(|permalink| permalink.eq_ignore_ascii_case(handle))
    });
    let by_name = users
        .iter()
        .position(|user| user.username.eq_ignore_ascii_case(handle));
    let index = by_permalink.or(by_name).unwrap_or(0);
    users.into_iter().nth(index)
}

/// The `@handle` that opens this user again: the permalink (unique), not
/// the display name (anyone can be called “A”).
fn user_handle(user: &User) -> String {
    user.permalink
        .clone()
        .filter(|permalink| !permalink.is_empty())
        .unwrap_or_else(|| user.username.clone())
}

/// Display name with the verified tick.
fn display_name(user: &User) -> String {
    let name = clean_text(&user.username);
    if user.verified == Some(true) {
        format!("{name} ✓")
    } else {
        name
    }
}

/// “Full Name · City, CC”, whatever of it the profile has.
fn profile_details(user: &User) -> String {
    let mut parts = Vec::new();
    if let Some(name) = user.full_name.as_deref().map(clean_text)
        && !name.is_empty()
        && name != user.username
    {
        parts.push(name);
    }
    let place: Vec<String> = [user.city.as_deref(), user.country_code.as_deref()]
        .into_iter()
        .flatten()
        .map(clean_text)
        .filter(|part| !part.is_empty())
        .collect();
    if !place.is_empty() {
        parts.push(place.join(", "));
    }
    parts.join(" · ")
}

/// The first `max` non-empty lines of the bio.
fn bio_lines(user: &User, max: usize) -> Vec<String> {
    user.description
        .as_deref()
        .unwrap_or("")
        .lines()
        .map(clean_text)
        .filter(|line| !line.is_empty())
        .take(max)
        .collect()
}

/// User-supplied text without escape sequences or control characters, so
/// nothing in a bio or a name can restyle the terminal.
fn clean_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                // CSI: parameters up to a final byte in @..~.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// The own profile's history tab: SoundCloud's listening history when the
/// session allows it (`true`), else what was played in scl here.
async fn profile_history(client: &Client) -> (Vec<Track>, bool) {
    if let Some(tracks) = bounded(client.me_play_history(30)).await
        && !tracks.is_empty()
    {
        return (tracks, true);
    }
    (resolve_recent(client, history_tracks(30)).await, false)
}

/// Fetch and decode a profile picture, shrunk to `max_width` pixels so the
/// per-frame ASCII render stays cheap. `None` on any failure.
async fn fetch_profile_image(url: Option<String>, max_width: u32) -> Option<image::DynamicImage> {
    // The default size is 100×100; a bigger one samples into a cleaner face.
    let url = url?.replace("-large.", "-t300x300.");
    let bytes = tokio::time::timeout(SECTION_TIMEOUT, art::fetch_bytes(&url))
        .await
        .ok()?
        .ok()?;
    tokio::task::spawn_blocking(move || {
        let img = art::decode(&bytes).ok()?;
        Some(if img.width() > max_width {
            img.resize(
                max_width,
                max_width.saturating_mul(4),
                image::imageops::FilterType::Triangle,
            )
        } else {
            img
        })
    })
    .await
    .ok()?
}

/// The site's profile header in ASCII: the banner across the page, the round
/// avatar on its left, the name and handle in dark boxes beside it. Users
/// without a banner get a wash of their avatar's colors. `cols` wide rows.
fn profile_banner(theme: &Theme, profile: &Profile, cols: usize, rows: usize) -> Vec<String> {
    if rows == 0 || cols < 20 || !profile.has_art() {
        return Vec::new();
    }
    let mut canvas = art::Canvas::new(cols, rows);
    if let Some(banner) = &profile.banner {
        // A little darker than the photo so the avatar and labels stand out.
        let paint = art::Paint {
            shade: 0.65,
            ..art::Paint::default()
        };
        canvas.image(banner, (0, 0, cols, rows), paint);
    } else if let Some(avatar) = &profile.avatar {
        // Dark enough that it reads as a dotted texture, not a wall of glyphs.
        let wash = avatar.resize_exact(6, 2, image::imageops::FilterType::Triangle);
        let paint = art::Paint {
            crop: false,
            shade: 0.3,
            ..art::Paint::default()
        };
        canvas.image(&wash, (0, 0, cols, rows), paint);
    }
    let mut x = 2;
    if let Some(avatar) = &profile.avatar {
        let size = rows.saturating_sub(2).max(3).min(rows);
        let width = (size * 2).min(cols / 3);
        let top = (rows - size) / 2;
        canvas.clear_ellipse((1, top.saturating_sub(1), width + 2, (size + 2).min(rows)));
        let paint = art::Paint {
            round: true,
            solid: true,
            ..art::Paint::default()
        };
        canvas.image(avatar, (2, top, width, size), paint);
        x = 2 + width + 3;
    }
    let user = &profile.user;
    let room = cols.saturating_sub(x + 1);
    if room >= 6 {
        let boxed = |text: &str| format!(" {} ", truncate(text, room.saturating_sub(2)));
        let ink = [18, 18, 18];
        let top = 1.min(rows - 1);
        canvas.label(
            (x, top),
            &boxed(&display_name(user)),
            [255, 255, 255],
            ink,
            true,
        );
        if rows > 2 {
            canvas.label(
                (x, top + 1),
                &boxed(&format!("@{}", user_handle(user))),
                [205, 205, 205],
                ink,
                false,
            );
        }
        let details = profile_details(user);
        if rows > 3 && !details.is_empty() {
            canvas.label((x, top + 2), &boxed(&details), [170, 170, 170], ink, false);
        }
    }
    canvas.lines(theme.enabled)
}

/// Top border, header (banner or text), stats and bio: shared by the page
/// and the piped print.
fn profile_head(
    theme: &Theme,
    profile: &Profile,
    banner: &[String],
    layout: ProfileLayout,
    width: usize,
    tick: Option<u64>,
) -> Vec<String> {
    let inner = width.saturating_sub(2);
    let user = &profile.user;
    let mut lines = vec![
        table_top(theme, &format!("@{}", user_handle(user)), width, tick)
            .trim_end_matches('\n')
            .to_string(),
    ];
    if layout.art_rows > 0 && !banner.is_empty() {
        for row in banner {
            lines.push(format!("{}{row}{}", theme.dim("│"), theme.dim("│")));
        }
    } else {
        let name = truncate(&display_name(user), inner.saturating_sub(2));
        lines.push(frame_line(
            theme,
            &theme.accent_bold(&name),
            display_width(&name),
            inner,
        ));
        let mut sub = format!("@{}", user_handle(user));
        let details = profile_details(user);
        if !details.is_empty() {
            sub.push_str(&format!(" · {details}"));
        }
        let sub = truncate(&sub, inner.saturating_sub(2));
        lines.push(frame_line(
            theme,
            &theme.dim(&sub),
            display_width(&sub),
            inner,
        ));
    }

    // Stats: followers and following open the people lists.
    let mut plain = Vec::new();
    let mut painted = Vec::new();
    if let Some(n) = user.followers_count {
        let noun = if n == 1 { "follower" } else { "followers" };
        let text = format!("{} {noun}", fmt_count(n));
        painted.push(tui::button(PROFILE_FOLLOWERS_HIT, &theme.bold(&text)));
        plain.push(text);
    }
    if let Some(n) = user.followings_count {
        let text = format!("{} following", fmt_count(n));
        painted.push(tui::button(PROFILE_FOLLOWING_HIT, &theme.bold(&text)));
        plain.push(text);
    }
    if let Some(n) = user.track_count {
        let noun = if n == 1 { "track" } else { "tracks" };
        let text = format!("{} {noun}", fmt_count(n));
        painted.push(theme.dim(&text));
        plain.push(text);
    }
    if let Some(plan) = user.plan.as_deref().filter(|plan| !plan.is_empty()) {
        let text = format!("{plan} plan");
        painted.push(theme.dim(&text));
        plain.push(text);
    }
    let stats_plain = plain.join(" · ");
    if display_width(&stats_plain) <= inner.saturating_sub(2) {
        let stats = painted.join(&theme.dim(" · "));
        lines.push(frame_line(
            theme,
            &stats,
            display_width(&stats_plain),
            inner,
        ));
    } else {
        let stats = truncate(&stats_plain, inner.saturating_sub(2));
        lines.push(frame_line(
            theme,
            &theme.dim(&stats),
            display_width(&stats),
            inner,
        ));
    }
    for line in bio_lines(user, layout.bio_rows) {
        let line = truncate(&line, inner.saturating_sub(2));
        lines.push(frame_line(
            theme,
            &theme.dim(&line),
            display_width(&line),
            inner,
        ));
    }
    lines
}

/// The tabs row and its underline (the active tab underlined in the
/// accent, like the site). Falls back to `‹ likes ›  5/6` when narrow.
fn profile_tabs(theme: &Theme, profile: &Profile, active: usize, inner: usize) -> [String; 2] {
    let room = inner.saturating_sub(2);
    let rule = |segments: &[(usize, bool)]| {
        let mut out = theme.dim("├─");
        let mut used = 1;
        for &(width, on) in segments {
            out.push_str(&if on {
                theme.accent_bold(&"━".repeat(width))
            } else {
                theme.dim(&"─".repeat(width))
            });
            used += width;
        }
        out.push_str(&theme.dim(&format!("{}┤", "─".repeat(inner.saturating_sub(used)))));
        out
    };
    for (counts, gap) in [(true, 3), (false, 2), (false, 1)] {
        let labels: Vec<String> = profile
            .tabs
            .iter()
            .map(|tab| match tab.shown_count() {
                Some(n) if counts => format!("{} {}", tab.label, fmt_count(n)),
                _ => tab.label.to_string(),
            })
            .collect();
        let total: usize = labels.iter().map(|l| display_width(l)).sum::<usize>()
            + gap * labels.len().saturating_sub(1);
        if total > room {
            continue;
        }
        let mut row = String::new();
        let mut segments = Vec::new();
        for (index, label) in labels.iter().enumerate() {
            if index > 0 {
                row.push_str(&" ".repeat(gap));
                segments.push((gap, false));
            }
            let on = index == active;
            let styled = if on {
                theme.accent_bold(label)
            } else {
                theme.dim(label)
            };
            row.push_str(&tui::button(PROFILE_TAB_HIT + index as u32, &styled));
            segments.push((display_width(label), on));
        }
        return [frame_line(theme, &row, total, inner), rule(&segments)];
    }
    let tab = &profile.tabs[active];
    let label = tab.label;
    let position = format!("  {}/{}", active + 1, profile.tabs.len());
    let row = format!(
        "{} {} {}{}",
        tui::button(PROFILE_TAB_PREV, &theme.dim("‹")),
        theme.accent_bold(label),
        tui::button(PROFILE_TAB_NEXT, &theme.dim("›")),
        theme.dim(&position)
    );
    let width = display_width(label) + 4 + display_width(&position);
    [
        frame_line(theme, &row, width, inner),
        rule(&[(2, false), (display_width(label), true)]),
    ]
}

/// One list row of a profile tab.
fn profile_row(
    theme: &Theme,
    tab: &ProfileTabData,
    index: usize,
    selected: bool,
    current: Option<u64>,
    inner: usize,
) -> String {
    let marker = if selected { "›" } else { " " };
    let room = inner.saturating_sub(2);
    let (plain, painted) = match &tab.items {
        ProfileItems::Tracks(tracks) => {
            let track = &tracks[index];
            let playing = current == Some(track.id);
            let number = format!("{:>2}", index + 1);
            let mut meta = String::new();
            if matches!(tab.label, "popular" | "tracks")
                && let Some(plays) = track.playback_count
            {
                meta.push_str(&format!("▶ {}  ", fmt_count(plays)));
            }
            meta.push_str(&track.duration_label());
            let fixed = 2 + number.len() + 2 + 2 + display_width(&meta);
            let text_w = room.saturating_sub(fixed).max(6);
            let title = format!(
                "{} — {}",
                clean_text(&track.title),
                clean_text(track.artist())
            );
            let text = pad(&truncate(&title, text_w), text_w);
            let plain = format!("{marker} {number}  {text}  {meta}");
            let painted = if selected {
                theme.accent_bold(&plain)
            } else if playing {
                theme.accent(&plain)
            } else {
                format!(
                    "{marker} {}  {text}  {}",
                    theme.dim(&number),
                    theme.dim(&meta)
                )
            };
            (plain, painted)
        }
        ProfileItems::Playlists(playlists) => {
            let playlist = &playlists[index];
            let mut meta = match playlist.track_count {
                Some(1) => "1 track".to_string(),
                Some(n) => format!("{n} tracks"),
                None => String::new(),
            };
            if playlist.is_album {
                meta.push_str(if meta.is_empty() {
                    "album"
                } else {
                    " · album"
                });
            }
            let text_w = room.saturating_sub(4 + display_width(&meta)).max(6);
            let text = pad(&truncate(&clean_text(&playlist.title), text_w), text_w);
            let plain = format!("{marker} {text}  {meta}");
            let painted = if selected {
                theme.accent_bold(&plain)
            } else {
                format!("{marker} {text}  {}", theme.dim(&meta))
            };
            (plain, painted)
        }
    };
    tui::hit(
        index as u32,
        &frame_line(theme, &painted, display_width(&plain), inner),
    )
}

/// The interactive profile page. Returns the block and its row count.
fn profile_view(
    theme: &Theme,
    profile: &Profile,
    banner: &[String],
    view: &ProfileView,
    width: usize,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = profile_head(theme, profile, banner, view.layout, width, Some(view.tick));
    lines.extend(profile_tabs(theme, profile, view.tab, inner));

    let tab = &profile.tabs[view.tab];
    let items = tab.len();
    // Keep the page the same height on every tab.
    let tallest = profile
        .tabs
        .iter()
        .map(ProfileTabData::len)
        .max()
        .unwrap_or(0);
    let rows = view.layout.list_rows.min(tallest.max(3)).max(1);
    let selected = view.selected.min(items.saturating_sub(1));
    let start = if items > rows {
        selected.saturating_sub(rows / 2).min(items - rows)
    } else {
        0
    };
    let end = (start + rows).min(items);
    for index in start..end {
        lines.push(profile_row(
            theme,
            tab,
            index,
            index == selected,
            view.current,
            inner,
        ));
    }
    if items == 0 {
        let message = format!("·  {}", tab.empty_message());
        let message = truncate(&message, inner.saturating_sub(2));
        lines.push(frame_line(
            theme,
            &theme.dim(&message),
            display_width(&message),
            inner,
        ));
    }
    let shown = (end - start).max(usize::from(items == 0));
    for _ in shown..rows {
        lines.push(frame_line(theme, "", 0, inner));
    }

    let hint = match tab.items {
        ProfileItems::Tracks(_) => "←/→ tabs · f followers · Esc back",
        ProfileItems::Playlists(_) => "←/→ tabs · f followers · Esc back",
    };
    let mut right = String::new();
    if let Some(note) = tab.note {
        right.push_str(note);
    }
    if items > rows {
        if !right.is_empty() {
            right.push_str(" · ");
        }
        right.push_str(&format!("{}/{items}", selected + 1));
    }
    let room = inner.saturating_sub(2);
    let right_w = display_width(&right);
    let hint = truncate(hint, room.saturating_sub(right_w + 2).max(8));
    let gap = room.saturating_sub(display_width(&hint) + right_w);
    let footer = format!(
        "{}{}{}",
        theme.dim(&hint),
        " ".repeat(gap),
        theme.dim(&right)
    );
    lines.push(frame_line(
        theme,
        &footer,
        display_width(&hint) + gap + right_w,
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// `profile` when piped: the header, then a few rows of every tab.
fn profile_print(theme: &Theme, profile: &Profile, width: usize) -> String {
    let inner = width.saturating_sub(2);
    let layout = ProfileLayout {
        art_rows: if profile.has_art() { 8 } else { 0 },
        bio_rows: 2,
        list_rows: 5,
    };
    let banner = profile_banner(theme, profile, inner, layout.art_rows);
    let mut lines = profile_head(theme, profile, &banner, layout, width, None);
    for tab in &profile.tabs {
        lines.push(format!(
            "{}{}{}",
            theme.dim("├"),
            theme.dim(&"─".repeat(inner)),
            theme.dim("┤")
        ));
        let title = match tab.shown_count() {
            Some(n) => format!("{} · {}", tab.label, fmt_count(n)),
            None => tab.label.to_string(),
        };
        lines.push(frame_line(
            theme,
            &theme.accent_bold(&title),
            display_width(&title),
            inner,
        ));
        let items = tab.len();
        for index in 0..items.min(layout.list_rows) {
            lines.push(profile_row(theme, tab, index, false, None, inner));
        }
        if items == 0 {
            let message = format!("·  {}", tab.empty_message());
            let message = truncate(&message, inner.saturating_sub(2));
            lines.push(frame_line(
                theme,
                &theme.dim(&message),
                display_width(&message),
                inner,
            ));
        } else if items > layout.list_rows {
            let more = format!("· {} more", items - layout.list_rows);
            lines.push(frame_line(
                theme,
                &theme.dim(&more),
                display_width(&more),
                inner,
            ));
        }
    }
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// A scrollable list of users (`@handle · followers`), accent when highlighted.
/// Pure/testable.
fn users_view(
    theme: &Theme,
    title: &str,
    users: &[User],
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, title, width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    let max_rows = 12usize;
    let start = if users.len() > max_rows {
        selected
            .saturating_sub(max_rows / 2)
            .min(users.len() - max_rows)
    } else {
        0
    };
    let end = (start + max_rows).min(users.len());
    for (offset, user) in users[start..end].iter().enumerate() {
        let i = start + offset;
        let marker = if i == selected { "›" } else { " " };
        // The display name, then the unique @handle that opens the profile.
        let mut meta = format!("@{}", user_handle(user));
        if let Some(n) = user.followers_count {
            let noun = if n == 1 { "follower" } else { "followers" };
            meta.push_str(&format!(" · {} {noun}", fmt_count(n)));
        }
        let meta = truncate(&meta, inner / 2);
        let meta_w = display_width(&meta);
        let name = display_name(user);
        let text_w = inner.saturating_sub(6 + meta_w).max(8);
        let text = pad(&truncate(&name, text_w), text_w);
        let plain = format!("{marker} {text}  {meta}");
        let len = display_width(&plain);
        let colored = if i == selected {
            theme.accent_bold(&plain)
        } else {
            theme.dim(&plain)
        };
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    let hint = "Esc back";
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// Compact a count: 1234 → "1.2k", 2100000 → "2.1M".
fn fmt_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Wrap `text` to `width` columns, up to `max_lines`, each line truncated.
fn wrap_text(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if display_width(&current) + 1 + display_width(word) <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
        .into_iter()
        .take(max_lines)
        .map(|line| truncate(&line, width))
        .collect()
}

/// A read-only track info page: genre, plays, likes, upload date, tags and the
/// description. Pure/testable.
fn track_info_view(theme: &Theme, track: &Track, width: usize) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, &format!("♪ {}", track.title), width, None)
            .trim_end_matches('\n')
            .to_string(),
    ];
    let heading = truncate(
        &format!("{} — {}", track.title, track.artist()),
        inner.saturating_sub(1),
    );
    let heading_len = display_width(&heading);
    lines.push(frame_line(
        theme,
        &theme.accent_bold(&heading),
        heading_len,
        inner,
    ));

    let mut meta: Vec<String> = Vec::new();
    if let Some(genre) = track.genre.as_deref().filter(|g| !g.is_empty()) {
        meta.push(genre.to_string());
    }
    meta.push(track.duration_label());
    if let Some(plays) = track.playback_count {
        meta.push(format!("{} plays", fmt_count(plays)));
    }
    if let Some(likes) = track.likes_count {
        meta.push(format!("{} likes", fmt_count(likes)));
    }
    let meta = truncate(&meta.join(" · "), inner.saturating_sub(1));
    let meta_len = display_width(&meta);
    lines.push(frame_line(theme, &theme.dim(&meta), meta_len, inner));

    let mut extra: Vec<String> = Vec::new();
    if let Some(created) = track.created_at.as_deref() {
        let date = created.split('T').next().unwrap_or(created);
        extra.push(format!("uploaded {date}"));
    }
    if let Some(tags) = track.tag_list.as_deref().filter(|t| !t.is_empty()) {
        let tags: String = tags
            .split_whitespace()
            .map(|tag| format!("#{tag}"))
            .collect::<Vec<_>>()
            .join(" ");
        extra.push(tags);
    }
    if !extra.is_empty() {
        let extra = truncate(&extra.join(" · "), inner.saturating_sub(1));
        let extra_len = display_width(&extra);
        lines.push(frame_line(theme, &theme.dim(&extra), extra_len, inner));
    }

    let description = track.description.as_deref().unwrap_or("").trim();
    if !description.is_empty() {
        let divider = format!(
            "{}{}{}",
            theme.dim("├"),
            theme.dim(&"─".repeat(inner)),
            theme.dim("┤")
        );
        lines.push(divider);
        for line in wrap_text(description, inner.saturating_sub(1), 6) {
            let len = display_width(&line);
            lines.push(frame_line(theme, &theme.dim(&line), len, inner));
        }
    }
    if let Some(url) = track.permalink_url.as_deref() {
        let url = truncate(url, inner.saturating_sub(1));
        let len = display_width(&url);
        lines.push(frame_line(theme, &theme.dim(&url), len, inner));
    }
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// A read-only comments page. Each row: `@user · 1:17 · body`. Pure/testable.
fn comments_view(
    theme: &Theme,
    title: &str,
    comments: &[Comment],
    selected: usize,
    width: usize,
    tick: u64,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, title, width, Some(tick))
            .trim_end_matches('\n')
            .to_string(),
    ];
    let max_rows = 10usize;
    let start = if comments.len() > max_rows {
        selected
            .saturating_sub(max_rows / 2)
            .min(comments.len() - max_rows)
    } else {
        0
    };
    let end = (start + max_rows).min(comments.len());
    for (offset, comment) in comments[start..end].iter().enumerate() {
        let i = start + offset;
        let marker = if i == selected { "›" } else { " " };
        let user = comment
            .user
            .as_ref()
            .map(|u| u.username.clone())
            .unwrap_or_else(|| "someone".into());
        let at = comment
            .timestamp
            .map(|ms| fmt_time(ms as f64 / 1000.0))
            .unwrap_or_default();
        let body = comment.body.replace('\n', " ");
        let prefix = if at.is_empty() {
            format!("@{user}")
        } else {
            format!("@{user} · {at}")
        };
        let prefix_w = display_width(&prefix);
        let text_w = inner.saturating_sub(5 + prefix_w).max(8);
        let body = pad(&truncate(&body, text_w), text_w);
        let plain = format!("{marker} {prefix}  {body}");
        let len = display_width(&plain);
        let colored = if i == selected {
            theme.accent_bold(&plain)
        } else {
            theme.dim(&plain)
        };
        lines.push(tui::hit(i as u32, &frame_line(theme, &colored, len, inner)));
    }
    if comments.is_empty() {
        let msg = "no comments yet";
        lines.push(frame_line(
            theme,
            &theme.dim(msg),
            display_width(msg),
            inner,
        ));
    }
    let hint = "Esc back";
    lines.push(frame_line(
        theme,
        &theme.dim(hint),
        display_width(hint),
        inner,
    ));
    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// Entries → display rows.
fn to_rows(entries: Vec<Entry>) -> Vec<TrackRow> {
    entries
        .into_iter()
        .map(|entry| TrackRow {
            track: entry.track,
            skip: entry.skip,
        })
        .collect()
}

/// Base entries (likes + trending) plus the search panel's current rows,
/// deduped by track id so every song stays distinct.
fn merge_entries(base: &[Entry], extra: Vec<Entry>) -> Vec<Entry> {
    let mut seen: std::collections::HashSet<u64> = base.iter().map(|e| e.track.id).collect();
    let mut out = base.to_vec();
    for entry in extra {
        if seen.insert(entry.track.id) {
            out.push(entry);
        }
    }
    out
}

// -------------------------------------------------------------- live view

/// Block glyphs used for the animated level bars, low → high.
const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// What a keystroke in the live view should do. Kept pure so it is testable.
#[derive(Debug, PartialEq)]
enum LiveAction {
    TogglePause,
    Next,
    Prev,
    Seek(f64),
    Volume(f64),
    Exit,
    None,
}

fn live_key(key: KeyEvent) -> LiveAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => LiveAction::Exit,
        KeyCode::Char('q') => LiveAction::Exit,
        KeyCode::Char('c') if ctrl => LiveAction::Exit,
        KeyCode::Char(' ') | KeyCode::Char('p') => LiveAction::TogglePause,
        KeyCode::Char('n') => LiveAction::Next,
        KeyCode::Char('b') => LiveAction::Prev,
        KeyCode::Left => LiveAction::Seek(-5.0),
        KeyCode::Right => LiveAction::Seek(5.0),
        KeyCode::Up | KeyCode::Char('+') | KeyCode::Char('=') => LiveAction::Volume(5.0),
        KeyCode::Down | KeyCode::Char('-') => LiveAction::Volume(-5.0),
        _ => LiveAction::None,
    }
}

/// Heights (0..=7) for `n` animated level bars at a given animation frame.
/// This is a smooth standing-wave animation scaled by the current volume —
/// it is *not* an analysis of the audio (the player exposes no live levels).
fn bar_heights(frame: u64, n: usize, volume: f64) -> Vec<usize> {
    let energy = (volume / 100.0).clamp(0.15, 1.25);
    let t = frame as f64 * 0.32;
    (0..n)
        .map(|i| {
            let x = i as f64;
            let wave = 0.5 + 0.5 * ((t + x * 0.55).sin() * 0.6 + (t * 1.7 + x * 0.31).sin() * 0.4);
            ((wave * energy * 7.0).round() as usize).min(7)
        })
        .collect()
}

/// Frame a colored body in `│ … │`, padding to the panel's inner width.
/// `plain_len` is the body's display length without ANSI codes.
fn frame_line(theme: &Theme, colored: &str, plain_len: usize, inner: usize) -> String {
    let pad = inner.saturating_sub(1 + plain_len);
    format!(
        "{} {}{}{}",
        theme.dim("│"),
        colored,
        " ".repeat(pad),
        theme.dim("│")
    )
}

/// The animated now-playing panel plus a key-hint line. Returns the rendered
/// block and its line count (used to redraw it in place). Pure/testable.
/// The four info lines (title, bars, progress, status) sized to `w` columns.
/// Each entry is (colored text, display width).
fn live_info_lines(
    theme: &Theme,
    track: &Track,
    snapshot: &PlayerSnapshot,
    frame: u64,
    active: bool,
    w: usize,
    shimmer: bool,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();

    let title = truncate(
        &format!("♪ {} — {}", track.title, track.artist()),
        w.saturating_sub(1),
    );
    let title_len = display_width(&title);
    out.push((theme.accent_bold(&title), title_len));

    let n = w.saturating_sub(1).min(64);
    let heights = bar_heights(frame, n, snapshot.volume);
    let bars: String = heights.iter().map(|&h| BLOCKS[h]).collect();
    let bars = if active {
        theme.accent(&bars)
    } else {
        theme.dim(&bars)
    };
    out.push((bars, n));

    let known = snapshot.duration > 0.0;
    let ratio = if known {
        (snapshot.position / snapshot.duration).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let time = if known {
        format!("  {}", position_label(snapshot.position, snapshot.duration))
    } else {
        "  --:-- / --:--".into()
    };
    let bar_width = w.saturating_sub(display_width(&time) + 1).clamp(8, 32);
    let bar = progress_bar(theme, ratio, bar_width, shimmer.then_some(frame));
    let bar = if known {
        tui::bar(LIVE_SEEK, &bar)
    } else {
        bar
    };
    let progress = format!("{bar}{}", theme.dim(&time));
    out.push((progress, bar_width + display_width(&time)));

    let state = if snapshot.paused {
        "⏸ paused"
    } else if active {
        "▶ playing"
    } else {
        "▪ loading"
    };
    let queue_pos = snapshot
        .queue_index
        .map(|i| format!(" · {}/{}", i + 1, snapshot.queue.len()))
        .unwrap_or_default();
    let status = format!(
        "vol {:.0}%{queue_pos} · {state}{}",
        snapshot.volume,
        modes_label(snapshot)
    );
    let status_len = display_width(&status);
    out.push((theme.dim(&status), status_len));

    out
}

/// Shuffle / repeat indicators for the status lines (empty when both off).
fn modes_label(snapshot: &PlayerSnapshot) -> String {
    let mut parts = Vec::new();
    if snapshot.shuffle {
        parts.push("⇄ shuffle");
    }
    match snapshot.repeat {
        RepeatMode::Off => {}
        RepeatMode::All => parts.push("↻ all"),
        RepeatMode::One => parts.push("↻ one"),
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

/// The live now-playing panel. With a cover, it sits on the left and the info
/// lines on the right; without one, the info fills the width. Returns the
/// rendered block and its line count (used to redraw it in place).
fn live_view(
    theme: &Theme,
    snapshot: &PlayerSnapshot,
    frame: u64,
    width: usize,
    cover: Option<&art::RenderedCover>,
    shimmer: bool,
) -> (String, usize) {
    let inner = width.saturating_sub(2);
    let mut lines = vec![
        table_top(theme, "now playing", width, shimmer.then_some(frame))
            .trim_end_matches('\n')
            .to_string(),
    ];

    match &snapshot.now_playing {
        Some(track) => {
            let active = snapshot.playing && !snapshot.paused;
            match cover {
                Some(c) => {
                    let info_width = inner.saturating_sub(c.cols + 2);
                    let info =
                        live_info_lines(theme, track, snapshot, frame, active, info_width, shimmer);
                    let box_rows = c.rows.max(info.len());
                    for r in 0..box_rows {
                        let left = c
                            .lines
                            .get(r)
                            .cloned()
                            .unwrap_or_else(|| " ".repeat(c.cols));
                        let (right, right_len) =
                            info.get(r).cloned().unwrap_or_else(|| (String::new(), 0));
                        let right = format!(
                            "{}{}",
                            right,
                            " ".repeat(info_width.saturating_sub(right_len))
                        );
                        let body = format!(" {} {}", left, right);
                        lines.push(format!("{}{}{}", theme.dim("│"), body, theme.dim("│")));
                    }
                }
                None => {
                    let info =
                        live_info_lines(theme, track, snapshot, frame, active, inner, shimmer);
                    for (content, len) in info {
                        lines.push(frame_line(theme, &content, len, inner));
                    }
                }
            }
        }
        None => {
            let msg = "nothing playing — q to go back";
            let len = display_width(msg);
            lines.push(frame_line(theme, &theme.dim(msg), len, inner));
        }
    }

    lines.push(
        table_bottom(theme, width)
            .trim_end_matches('\n')
            .to_string(),
    );
    let chip = |id: u32, label: &str| tui::button(id, &theme.accent(label));
    let toggle = if snapshot.paused {
        "▶ play"
    } else {
        "⏸ pause"
    };
    lines.push(format!(
        " {}  {}  {}  {}   {}",
        chip(LIVE_PREV, "⏮ back"),
        chip(LIVE_TOGGLE, toggle),
        chip(LIVE_NEXT, "⏭ next"),
        chip(LIVE_QUIT, "✕ close"),
        theme.dim("space pause · ←/→ seek · ↑/↓ volume · q close")
    ));

    let count = lines.len();
    let mut out = lines.join("\n");
    out.push('\n');
    (out, count)
}

/// Cover size for the live view: small enough to leave room for the info.
fn live_cover_size(width: usize) -> (usize, usize) {
    let cols = 18.min(width / 3).max(6);
    let rows = (cols / 2).max(3);
    (cols, rows)
}

/// Fetch and render a track's cover; `None` if it has no art or the fetch fails.
async fn fetch_cover(track: &Track, theme: &Theme, width: usize) -> Option<art::RenderedCover> {
    let url = track.cover_url("t300x300")?;
    let bytes = art::fetch_bytes(&url).await.ok()?;
    let img = art::decode(&bytes).ok()?;
    let (cols, rows) = live_cover_size(width);
    Some(art::render(&img, cols, rows, theme.enabled))
}

/// Hit ids in the live view.
const LIVE_SEEK: u32 = 1;
const LIVE_TOGGLE: u32 = 2;
const LIVE_NEXT: u32 = 3;
const LIVE_PREV: u32 = 4;
const LIVE_QUIT: u32 = 5;

/// How a title-word argument matches the current list.
enum EntryMatch {
    One(usize),
    Many(Vec<usize>),
    None,
}

/// Case-insensitive match of `arg` against each entry's "title artist".
fn match_entries(entries: &[Entry], arg: &str) -> EntryMatch {
    let needle = arg.trim().to_lowercase();
    if needle.is_empty() {
        return EntryMatch::None;
    }
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            format!("{} {}", entry.track.title, entry.track.artist())
                .to_lowercase()
                .contains(&needle)
        })
        .map(|(index, _)| index)
        .collect();
    match matches.len() {
        0 => EntryMatch::None,
        1 => EntryMatch::One(matches[0]),
        _ => EntryMatch::Many(matches),
    }
}

/// Random pick for "fresh finds": a shuffled seed and offset on every call,
/// so each launch and each `home` lands on a different corner of SoundCloud.
fn fresh_pick() -> (&'static str, u32) {
    let mut rng = Rng::from_entropy();
    let seed = FRESH_SEEDS[rng.below(FRESH_SEEDS.len() as u64) as usize];
    let offset = rng.below(80) as u32;
    (seed, offset)
}

/// One section's fetch with a hard time budget; failures become `None` so
/// the rest of the home page still renders.
async fn bounded<T>(request: impl Future<Output = crate::api::Result<T>>) -> Option<T> {
    tokio::time::timeout(SECTION_TIMEOUT, request)
        .await
        .ok()?
        .ok()
}

fn playlist_table(theme: &Theme, title: &str, playlists: &[Playlist]) -> String {
    let width = term_width();
    let inner = width.saturating_sub(2);
    let title_width = inner.saturating_sub(14).max(10);

    let mut out = String::new();
    out.push_str(&table_top(theme, title, width, None));
    let header = format!(
        " {:>2}  {}  {:>6} ",
        "#",
        pad("PLAYLIST", title_width),
        "TRACKS"
    );
    let _ = writeln!(
        out,
        "{}{}{}",
        theme.dim("│"),
        theme.dim(&header),
        theme.dim("│")
    );
    out.push_str(&table_rule(theme, width));

    if playlists.is_empty() {
        let message = truncate("·  no playlists here yet", inner.saturating_sub(1));
        let _ = writeln!(
            out,
            "{}",
            frame_line(theme, &theme.dim(&message), display_width(&message), inner)
        );
    }
    for (index, playlist) in playlists.iter().enumerate() {
        let body = format!(
            " {:>2}  {}  {:>6} ",
            index + 1,
            pad(&playlist.title, title_width),
            playlist.track_count.unwrap_or(0)
        );
        let line = format!("{}{}{}", theme.dim("│"), body, theme.dim("│"));
        let _ = writeln!(out, "{}", tui::hit(index as u32, &line));
    }

    out.push_str(&table_bottom(theme, width));
    let _ = writeln!(
        out,
        "{}",
        theme.dim(&format!("{} playlists", playlists.len()))
    );
    out
}

fn table_top(theme: &Theme, title: &str, width: usize, tick: Option<u64>) -> String {
    let label = format!(" {} ", truncate(title, width.saturating_sub(8)));
    let fill = width.saturating_sub(display_width(&label) + 3);
    let styled = match tick {
        Some(t) => theme.shimmer(&label, t),
        None => theme.accent_bold(&label),
    };
    format!(
        "{}{}{}\n",
        theme.dim("╭─"),
        styled,
        theme.dim(&format!("{}╮", "─".repeat(fill)))
    )
}

fn table_rule(theme: &Theme, width: usize) -> String {
    format!(
        "{}\n",
        theme.dim(&format!("├{}┤", "─".repeat(width.saturating_sub(2))))
    )
}

fn table_bottom(theme: &Theme, width: usize) -> String {
    format!(
        "{}\n",
        theme.dim(&format!("╰{}╯", "─".repeat(width.saturating_sub(2))))
    )
}

/// Lines reserved at the bottom of the terminal: the player bar sits one line
/// above the always-on chat/command input bar.
const PLAYER_BAR_LINES: u16 = 1;
/// The chat bar is a rounded box: top border, input line, bottom border.
const CHAT_BAR_LINES: u16 = 3;
const BOTTOM_BARS: u16 = PLAYER_BAR_LINES + CHAT_BAR_LINES;
/// Chosen banner height, recomputed from the terminal size.
static BANNER_HEIGHT: AtomicU16 = AtomicU16::new(0);

fn banner_height() -> u16 {
    BANNER_HEIGHT.load(Ordering::Relaxed)
}

/// The always-on bottom player: state icon, song, a progress line that fills as
/// the track plays, and the time — all on one line, fitted to `width`.
/// A horizontal progress bar. When `tick` is `Some`, the already-played (filled)
/// portion shimmers with the same moving glint as the panel headers; the
/// playhead knob stays bright and the unplayed remainder stays dim. The bar is
/// always exactly `width` display columns.
fn progress_bar(theme: &Theme, ratio: f64, width: usize, tick: Option<u64>) -> String {
    let filled = (ratio * width as f64).round() as usize;
    let played = |s: &str| match tick {
        Some(t) => theme.shimmer(s, t),
        None => theme.accent(s),
    };
    if filled == 0 {
        format!("{}{}", theme.accent("╺"), theme.dim(&"─".repeat(width - 1)))
    } else if filled >= width {
        played(&"━".repeat(width))
    } else {
        format!(
            "{}{}{}",
            played(&"━".repeat(filled - 1)),
            theme.accent("╸"),
            theme.dim(&"─".repeat(width - filled))
        )
    }
}

/// Redraw the bottom player bar on a timer while `active` is set. Paused during
/// the full-screen home/live views (they own the screen then).
/// The terminal title for a snapshot: `▶ Title — Artist` (or a paused/idle
/// variant). Pure/testable.
fn window_title(snapshot: &PlayerSnapshot) -> String {
    match &snapshot.now_playing {
        Some(track) => {
            let state = if snapshot.paused { "⏸" } else { "▶" };
            format!("{state} {} — {}", track.title, track.artist())
        }
        None => "soundcli".into(),
    }
}

/// The playback engine's last status when it reports a problem (a missing
/// player, a failed stream) rather than routine progress.
fn engine_problem(snapshot: &PlayerSnapshot) -> Option<&str> {
    let status = snapshot.status.trim();
    let routine = status.is_empty()
        || status.starts_with("playing")
        || matches!(status, "end of queue" | "queue cleared");
    (!routine).then_some(status)
}

/// A track is queued but mpv has not reported it loaded yet. (mpv reports
/// `pause` mid-load, so `paused` alone would claim the user paused it.)
fn starting(snapshot: &PlayerSnapshot) -> bool {
    snapshot.now_playing.is_some()
        && !snapshot.playing
        && !snapshot.paused
        && snapshot.status != "end of queue"
        && engine_problem(snapshot).is_none()
}

/// Plain-text (no ANSI) one-line status used for pop-up toasts (`vol`,
/// `pause`, `next`…). The player bar keeps the live position.
fn plain_status_brief(snapshot: &PlayerSnapshot) -> String {
    let Some(track) = &snapshot.now_playing else {
        return engine_problem(snapshot)
            .unwrap_or("nothing playing yet")
            .to_string();
    };
    let state = if starting(snapshot) || snapshot.duration <= 0.0 {
        "◌ starting"
    } else if snapshot.paused {
        "⏸ paused"
    } else {
        "▶ playing"
    };
    let pos = snapshot
        .queue_index
        .map(|index| format!(" ({}/{})", index + 1, snapshot.queue.len()))
        .unwrap_or_default();
    format!("{state}  {} — {}{pos}", track.title, track.artist())
}

fn status_line(theme: &Theme, snapshot: &PlayerSnapshot) -> String {
    let Some(track) = &snapshot.now_playing else {
        return theme.dim("▪ nothing playing yet — try the search bar or `play <words>`");
    };

    let state = if snapshot.paused {
        "⏸"
    } else if snapshot.playing {
        "▶"
    } else {
        "▪"
    };
    let ratio = if snapshot.duration > 0.0 {
        (snapshot.position / snapshot.duration).clamp(0.0, 1.0)
    } else {
        0.0
    };
    // Progress bar with a knob at the playhead: ━━━╸────── (one-shot, no shimmer).
    let bar_width: usize = 24;
    let bar = progress_bar(theme, ratio, bar_width, None);
    let known = snapshot.duration > 0.0;
    let position = if known {
        fmt_time(snapshot.position)
    } else {
        "--:--".into()
    };
    let duration = if known {
        fmt_time(snapshot.duration)
    } else {
        "--:--".into()
    };
    let queue_pos = snapshot
        .queue_index
        .map(|index| format!(" · {}/{}", index + 1, snapshot.queue.len()));

    format!(
        "{} {}  {}  {}  {}{}{}",
        theme.accent(state),
        theme.bold(&format!("{} — {}", track.title, track.artist())),
        bar,
        theme.dim(&format!("{position} / {duration}")),
        theme.dim(&format!("vol {:.0}%", snapshot.volume)),
        queue_pos.map(|pos| theme.dim(&pos)).unwrap_or_default(),
        theme.dim(&modes_label(snapshot))
    )
}

fn fmt_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".into();
    }
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// `1:23 / 3:45`, with the position padded to the duration's width so the
/// label keeps one width for the whole track (and a hovered time fits in it).
fn position_label(position: f64, duration: f64) -> String {
    let total = fmt_time(duration);
    format!(
        "{:>width$} / {total}",
        fmt_time(position),
        width = display_width(&total)
    )
}

/// Human "time ago" for the history list.
fn fmt_ago(secs: u64) -> String {
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

fn parse_seconds(input: &str) -> Result<f64, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("expected seconds or m:ss".into());
    }
    if let Some((minutes, seconds)) = input.split_once(':') {
        let minutes: f64 = minutes
            .parse()
            .map_err(|_| format!("bad minutes in {input:?}"))?;
        let seconds: f64 = seconds
            .parse()
            .map_err(|_| format!("bad seconds in {input:?}"))?;
        if !(0.0..60.0).contains(&seconds) {
            return Err("seconds must be under 60".into());
        }
        Ok(minutes * 60.0 + seconds)
    } else {
        input
            .parse()
            .map_err(|_| format!("bad time {input:?} — use seconds or m:ss"))
    }
}

fn parse_volume(input: &str) -> Result<f64, String> {
    let value: f64 = input
        .trim()
        .parse()
        .map_err(|_| format!("bad volume {input:?} — use 0-100"))?;
    if !(0.0..=130.0).contains(&value) {
        return Err("volume must be between 0 and 130".into());
    }
    Ok(value)
}

/// Display columns a string occupies (emoji/CJK count as 2, combining marks 0).
/// Using this instead of `chars().count()` keeps rows from exceeding the
/// terminal width and wrapping, which would break the in-place redraws.
///
/// `unicode-width` alone under-counts emoji forced to emoji presentation by a
/// variation selector (e.g. `👁️` = eye + U+FE0F renders 2 columns but measures
/// 1), so bump those back up to 2.
fn display_width(text: &str) -> usize {
    let mut width = 0;
    let mut last_base_width = 0;
    for c in text.chars() {
        if c == '\u{FE0F}' {
            if last_base_width == 1 {
                width += 1;
            }
            continue;
        }
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        width += w;
        last_base_width = w;
    }
    width
}

fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_string();
    }
    // Leave one column for the ellipsis. Grow the output until it would exceed
    // the target display width (short strings, so the re-measure is cheap).
    let target = width.saturating_sub(1);
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if display_width(&out) > target {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

fn pad(text: &str, width: usize) -> String {
    let truncated = truncate(text, width);
    let length = display_width(&truncated);
    format!("{}{}", truncated, " ".repeat(width.saturating_sub(length)))
}

/// The UI's content width (the terminal minus its scrollbar gutter) while
/// it runs; `usize::MAX` otherwise.
static WIDTH_LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

fn term_width() -> usize {
    // Track the real width closely so a narrowed window doesn't get 60-column
    // tables wrapped by the terminal. 40 is the practical floor: below that the
    // fixed table columns themselves stop fitting.
    (tui::terminal_size().0 as usize)
        .min(WIDTH_LIMIT.load(Ordering::Relaxed))
        .clamp(40, 120)
}

fn split_command(line: &str) -> (&str, &str) {
    match line.find(char::is_whitespace) {
        Some(index) => (&line[..index], line[index..].trim()),
        None => (line, ""),
    }
}

fn classify_track(track: Track) -> Entry {
    let skip = match adblock::classify(&track) {
        Playability::Playable => None,
        Playability::Skip(reason) if drm_handles(reason) => None,
        Playability::Skip(reason) => Some(reason),
    };
    Entry { track, skip }
}

fn classify_entries(tracks: Vec<Track>) -> Vec<Entry> {
    tracks.into_iter().map(classify_track).collect()
}

/// DRM-only tracks are playable where the OS ships a DRM (FairPlay on
/// macOS, PlayReady on Windows).
fn drm_handles(reason: SkipReason) -> bool {
    crate::drm::SUPPORTED && reason == SkipReason::DrmOnly
}

// ---------------------------------------------------------------- spinner

struct Spinner {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Spinner {
    fn start(theme: &Theme, label: &str) -> Self {
        if !theme.enabled {
            return Self {
                stop: Arc::new(AtomicBool::new(false)),
                handle: None,
            };
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let theme = *theme;
        let label = label.to_string();
        let handle = std::thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut index = 0;
            while !stop_flag.load(Ordering::Relaxed) {
                print!(
                    "\r\x1b[2K{} {}",
                    theme.accent(FRAMES[index % FRAMES.len()]),
                    theme.shimmer(&format!("{label}…"), index as u64)
                );
                let _ = io::stdout().flush();
                index += 1;
                std::thread::sleep(Duration::from_millis(80));
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::User;

    fn track(title: &str, artist: &str, seconds: u64) -> Track {
        Track {
            id: title.len() as u64,
            title: title.into(),
            user: Some(User {
                username: artist.into(),
                ..Default::default()
            }),
            duration: Some(seconds * 1000),
            ..Default::default()
        }
    }

    #[test]
    fn formats_times() {
        assert_eq!(fmt_time(0.0), "0:00");
        assert_eq!(fmt_time(65.0), "1:05");
        assert_eq!(fmt_time(3725.0), "1:02:05");
    }

    #[test]
    fn parses_seek_and_volume() {
        assert_eq!(parse_seconds("10").unwrap(), 10.0);
        assert_eq!(parse_seconds("1:12").unwrap(), 72.0);
        assert!(parse_seconds("1:99").is_err());
        assert_eq!(parse_volume("50").unwrap(), 50.0);
        assert!(parse_volume("131").is_err());
    }

    #[test]
    fn truncates_and_pads() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("abcdef", 4), "abc…");
    }

    #[test]
    fn display_width_counts_emoji_as_two_columns() {
        assert_eq!(display_width("ab"), 2);
        assert_eq!(display_width("👁️"), 2);
        // Padding/truncation must respect display columns, not char count.
        assert_eq!(display_width(&pad("👁️", 6)), 6);
        assert_eq!(display_width(&truncate("👁️👁️👁️", 5)), 5);
    }

    #[test]
    fn sparkle_icons_are_single_column() {
        // The Claude-style glyphs must be 1 column so they can't re-introduce
        // the line-wrap that broke the home redraw.
        for icon in [
            ICON_LIKES,
            ICON_TRENDING,
            ICON_SEARCH,
            ICON_STREAM,
            ICON_RECENT,
            BULLET,
        ] {
            assert_eq!(display_width(icon), 1, "icon {icon} must be one column");
        }
    }

    #[test]
    fn emoji_track_row_does_not_exceed_panel_width() {
        // Regression: an emoji artist used to make the row 1 column too wide,
        // wrapping the line and breaking the home redraw (staircase).
        let row = TrackRow {
            track: track("night drive", "👁️", 127),
            skip: None,
        };
        for width in [40usize, 59, 80] {
            let line = track_row_compact(&plain_theme(), None, &row, width, None);
            assert_eq!(
                display_width(line.trim_end_matches('\n')),
                width,
                "emoji row must be exactly the panel width (no wrap)"
            );
        }
    }

    #[test]
    fn rich_rows_show_stats_and_keep_the_width() {
        let mut t = track("lady brown", "Nujabes", 198);
        t.playback_count = Some(322_900);
        t.likes_count = Some(8_100);
        let row = TrackRow {
            track: t,
            skip: None,
        };
        // Wide enough: the play/like suffix appears.
        let wide = track_row_compact(&plain_theme(), None, &row, 80, None);
        assert!(wide.contains("▶322.9k"), "plays shown: {wide}");
        assert!(wide.contains("♥8.1k"), "likes shown: {wide}");
        // Narrow: no suffix, and the width is still exact.
        let narrow = track_row_compact(&plain_theme(), None, &row, 50, None);
        assert!(!narrow.contains("▶"), "no stats when narrow");
        for width in [40usize, 50, 64, 80, 100] {
            let line = track_row_compact(&plain_theme(), None, &row, width, None);
            assert_eq!(
                display_width(line.trim_end_matches('\n')),
                width,
                "row must be exactly the panel width at {width}"
            );
        }
    }

    #[test]
    fn recent_playlists_view_shows_empty_state_and_rows() {
        let theme = plain_theme();
        let empty = recent_playlists_view(&theme, &[], 80, 5);
        assert!(empty.contains("no playlists yet"), "{empty}");
        // An empty box: top border, the message inside, bottom border.
        let rows: Vec<&str> = empty.lines().collect();
        assert_eq!(rows.len(), 3, "{empty}");
        assert!(rows[0].starts_with("╭─ recent playlists"), "{empty}");
        assert!(
            rows[1].starts_with('│') && rows[1].ends_with('│'),
            "{empty}"
        );
        assert!(rows[2].starts_with('╰'), "{empty}");
        assert_single_width(&empty);

        let recent = vec![crate::session::RecentPlaylist {
            id: 1,
            title: "Chill & Relax".into(),
            owner: "someone".into(),
            artwork_url: None,
            track_count: 12,
            is_album: false,
            opened_at: 0,
        }];
        let rendered = recent_playlists_view(&theme, &recent, 80, 5);
        assert!(rendered.contains("Chill & Relax"));
        assert!(rendered.contains("12 tracks"));
        assert!(rendered.contains("someone"));
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);

        let long = vec![crate::session::RecentPlaylist {
            id: 2,
            title: "A very long playlist title that should be truncated".into(),
            owner: "an owner with a rather long display name".into(),
            artwork_url: None,
            track_count: 1234,
            is_album: true,
            opened_at: 1,
        }];
        for width in [40usize, 60, 80, 120] {
            let rendered = recent_playlists_view(&theme, &long, width, 5);
            assert_single_width(&rendered);
        }

        // A short terminal shrinks the strip, and 0 hides it completely.
        let many: Vec<crate::session::RecentPlaylist> = (0..5)
            .map(|i| crate::session::RecentPlaylist {
                id: i,
                title: format!("Playlist {i}"),
                owner: String::new(),
                artwork_url: None,
                track_count: 1,
                is_album: false,
                opened_at: 0,
            })
            .collect();
        let one = recent_playlists_view(&theme, &many, 80, 1);
        assert!(one.contains("Playlist 0"));
        assert!(!one.contains("Playlist 1"));
        assert!(one.contains("4 more"));
        assert!(recent_playlists_view(&theme, &many, 80, 0).is_empty());
    }

    #[test]
    fn home_view_with_emoji_stays_within_terminal_width() {
        let sections = vec![HomeSection {
            icon: "♥",
            title: "your likes".into(),
            rows: vec![TrackRow {
                track: track("night drive", "👁️", 127),
                skip: None,
            }],
        }];
        let rendered = home_view(&plain_theme(), &sections, None, None);
        let width = term_width();
        for line in rendered.lines() {
            assert!(
                display_width(line) <= width,
                "home row wider than terminal: {line:?}"
            );
        }
    }

    #[test]
    fn renders_a_track_table() {
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        let rows = vec![
            TrackRow {
                track: track("lady brown", "Nujabes", 198),
                skip: None,
            },
            TrackRow {
                track: track("blocked", "Label", 120),
                skip: Some(SkipReason::Blocked),
            },
        ];
        let rendered = track_table(&theme, "tracks for “nujabes”", &rows, Some(10));
        assert!(rendered.contains("lady brown"));
        assert!(rendered.contains("Nujabes"));
        assert!(rendered.contains("2 tracks · 1 marked"));
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn renders_a_playlist_table() {
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        let playlists = vec![Playlist {
            id: 1,
            title: "Modal Soul".into(),
            track_count: Some(12),
            ..Default::default()
        }];
        let rendered = playlist_table(&theme, "your playlists", &playlists);
        assert!(rendered.contains("Modal Soul"));
        assert!(rendered.contains("TRACKS"));
        assert!(rendered.contains("12"));
        assert_single_width(&rendered);
    }

    fn assert_single_width(table: &str) {
        let widths: std::collections::BTreeSet<usize> = table
            .lines()
            .filter(|line| {
                line.starts_with('╭')
                    || line.starts_with('│')
                    || line.starts_with('├')
                    || line.starts_with('╰')
            })
            .map(|line| line.chars().count())
            .collect();
        assert_eq!(
            widths.len(),
            1,
            "table rows must share one width: {widths:?}"
        );
    }

    #[test]
    fn status_line_shows_progress_and_volume() {
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        let snapshot = PlayerSnapshot {
            now_playing: Some(track("lady brown", "Nujabes", 198)),
            playing: true,
            position: 72.0,
            duration: 198.0,
            volume: 50.0,
            ..Default::default()
        };
        let line = status_line(&theme, &snapshot);
        assert!(line.contains("lady brown"));
        assert!(line.contains("1:12 / 3:18"));
        assert!(line.contains("vol 50%"));
    }

    #[test]
    fn status_line_shows_queue_position() {
        let theme = plain_theme();
        let queue: Vec<Track> = (0..5)
            .map(|i| track(&format!("t{i}"), "artist", 100))
            .collect();
        let snapshot = PlayerSnapshot {
            now_playing: Some(queue[2].clone()),
            playing: true,
            position: 10.0,
            duration: 100.0,
            volume: 50.0,
            queue,
            queue_index: Some(2),
            ..Default::default()
        };
        let line = status_line(&theme, &snapshot);
        assert!(line.contains("3/5"), "queue position: {line}");
    }

    #[test]
    fn progress_bar_played_portion_shimmers_and_keeps_width() {
        let theme = Theme {
            enabled: true,
            ..Theme::default()
        };
        let ansi = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
        let width_of = |s: &str| display_width(&ansi.replace_all(s, ""));
        // The played (filled) portion carries the truecolor shimmer glint.
        let bar = progress_bar(&theme, 0.5, 14, Some(3));
        assert!(
            bar.matches("\x1b[38;2;").count() >= 6,
            "played portion should shimmer per-character"
        );
        assert_eq!(width_of(&bar), 14);
        // Width is preserved at every fill level, with and without shimmer.
        for ratio in [0.0, 0.25, 0.5, 0.9, 1.0] {
            assert_eq!(width_of(&progress_bar(&theme, ratio, 14, Some(0))), 14);
            assert_eq!(width_of(&progress_bar(&theme, ratio, 14, None)), 14);
        }
        // Shimmer emits a color per played char; plain accent wraps them once.
        assert!(
            progress_bar(&theme, 0.5, 14, Some(3))
                .matches("\x1b[38;2;")
                .count()
                > progress_bar(&theme, 0.5, 14, None)
                    .matches("\x1b[38;2;")
                    .count()
        );
    }

    #[test]
    fn panel_header_shows_track_count() {
        let section = HomeSection {
            icon: "♥",
            title: "your likes".into(),
            rows: vec![
                TrackRow {
                    track: track("lady brown", "Nujabes", 198),
                    skip: None,
                },
                TrackRow {
                    track: track("feather", "NujabesMusic", 175),
                    skip: None,
                },
            ],
        };
        let lines = panel_lines(&plain_theme(), &section, 60, None, true, None, 0);
        assert!(lines[0].contains("your likes · 2"), "header: {}", lines[0]);
    }

    #[test]
    fn help_lists_core_commands() {
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        let help = help_text(&theme);
        for command in ["home", "search", "play", "queue", "now", "quit"] {
            assert!(help.contains(command), "missing {command}");
        }
    }

    fn plain_theme() -> Theme {
        Theme {
            enabled: false,
            ..Theme::default()
        }
    }

    /// Strip SGR sequences so visible widths can be compared on colored output.
    fn strip_ansi(text: &str) -> String {
        let re = regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap();
        re.replace_all(text, "").into_owned()
    }

    fn home_sections() -> Vec<HomeSection> {
        vec![
            HomeSection {
                icon: "♥",
                title: "your likes".into(),
                rows: vec![
                    TrackRow {
                        track: track("lady brown", "Nujabes", 198),
                        skip: None,
                    },
                    TrackRow {
                        track: track("feather", "NujabesMusic", 175),
                        skip: None,
                    },
                ],
            },
            HomeSection {
                icon: "▲",
                title: "trending now".into(),
                rows: vec![TrackRow {
                    track: track("know me better", "Nafe Smallz", 185),
                    skip: Some(SkipReason::Blocked),
                }],
            },
        ]
    }

    #[test]
    fn home_view_pairs_panels_two_per_row() {
        let rendered = home_view(&plain_theme(), &home_sections(), None, None);
        assert!(rendered.contains("♥ your likes"));
        assert!(rendered.contains("▲ trending now"));
        assert_eq!(rendered.matches('╭').count(), 2, "one panel per section");
        assert_eq!(rendered.matches('╰').count(), 2);
        // Both panels share the first line: two top borders side by side.
        let first = rendered.lines().next().unwrap();
        assert_eq!(first.matches('╭').count(), 2, "panels sit on one row");
        assert!(
            rendered.contains(&format!("{BULLET}  lady brown")),
            "dot bullets, not numbers"
        );
        assert!(rendered.contains("know me better"));
        assert!(
            !rendered.contains(" 1  lady brown"),
            "home rows must not carry row numbers"
        );
        assert!(!rendered.contains("\x1b["));
        assert_uniform_width(&rendered);
    }

    #[test]
    fn home_view_odd_panel_spans_full_width() {
        let mut sections = home_sections();
        sections.push(HomeSection {
            icon: "✦",
            title: "fresh finds · ambient".into(),
            rows: vec![
                TrackRow {
                    track: track("geo ambient", "beemilkz", 165),
                    skip: None,
                },
                TrackRow {
                    track: track("believe", "HLow", 189),
                    skip: None,
                },
            ],
        });
        let rendered = home_view(&plain_theme(), &sections, None, None);
        assert_eq!(rendered.matches('╭').count(), 3);
        let lines: Vec<&str> = rendered.lines().collect();
        let width = term_width();
        let half = (width - 1) / 2;
        assert_eq!(lines[0].chars().count(), half * 2 + 1, "paired row");
        assert_eq!(
            lines.last().unwrap().chars().count(),
            width,
            "the odd last panel spans the full width"
        );
        assert!(
            rendered.contains(&format!("{BULLET}  geo ambient")),
            "dot bullet"
        );
        assert!(rendered.contains("✦ fresh finds · ambient"));
    }

    #[test]
    fn home_view_pads_the_shorter_panel() {
        // home_sections: likes has 2 rows, trending only 1 — the pair must
        // still line up, with whitespace under the shorter panel.
        let rendered = home_view(&plain_theme(), &home_sections(), None, None);
        assert_uniform_width(&rendered);
        let lines: Vec<&str> = rendered.lines().collect();
        let width = term_width();
        let half = (width - 1) / 2;
        // Last line of the pair: left bottom border, right blank padding.
        let last = lines.last().unwrap();
        assert!(last.starts_with('╰'));
        assert_eq!(last.chars().count(), half * 2 + 1);
        let right: String = last.chars().skip(half + 1).collect();
        assert!(
            right.trim().is_empty(),
            "shorter panel is padded with blanks"
        );
    }

    #[test]
    fn home_view_marks_the_playing_row() {
        let sections = home_sections();
        let playing = sections[1].rows[0].track.id;
        let rendered = home_view(&plain_theme(), &sections, Some(playing), None);
        assert!(rendered.contains('▶'));
    }

    fn assert_uniform_width(rendered: &str) {
        let widths: std::collections::BTreeSet<usize> =
            rendered.lines().map(|line| line.chars().count()).collect();
        assert_eq!(
            widths.len(),
            1,
            "home lines must share one width: {widths:?}"
        );
    }

    #[test]
    fn push_section_dedupes_across_panels() {
        let mut sections = Vec::new();
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let shared = track("lady brown", "Nujabes", 198);
        push_section(
            &mut sections,
            &mut entries,
            &mut seen,
            "♥",
            "your likes",
            vec![shared.clone(), track("feather", "NujabesMusic", 175)],
        );
        push_section(
            &mut sections,
            &mut entries,
            &mut seen,
            "▲",
            "trending now",
            vec![shared, track("know me better", "Nafe Smallz", 185)],
        );
        assert_eq!(entries.len(), 3, "the shared track is only kept once");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].rows.len(), 1);
        assert_eq!(sections[1].rows[0].track.title, "know me better");
    }

    #[test]
    fn match_entries_finds_one_many_or_none() {
        let entries = classify_entries(vec![
            track("lady brown", "Nujabes", 198),
            track("feather", "NujabesMusic", 175),
            track("goose coat", "Surf7", 167),
        ]);
        assert!(matches!(
            match_entries(&entries, "goose"),
            EntryMatch::One(2)
        ));
        assert!(matches!(
            match_entries(&entries, "NUJABES"),
            EntryMatch::Many(_)
        ));
        assert!(matches!(match_entries(&entries, "zebra"), EntryMatch::None));
        assert!(matches!(match_entries(&entries, "  "), EntryMatch::None));
        if let EntryMatch::Many(indices) = match_entries(&entries, "nujabes") {
            assert_eq!(indices, vec![0, 1], "matches title and artist");
        }
    }

    #[test]
    fn push_section_skips_fully_duplicate_blocks() {
        let mut sections = Vec::new();
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let shared = track("lady brown", "Nujabes", 198);
        push_section(
            &mut sections,
            &mut entries,
            &mut seen,
            "♥",
            "a",
            vec![shared.clone()],
        );
        push_section(
            &mut sections,
            &mut entries,
            &mut seen,
            "▲",
            "b",
            vec![shared],
        );
        assert_eq!(sections.len(), 1, "an all-duplicate section is dropped");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn fresh_pick_stays_in_the_seed_list() {
        let (seed, offset) = fresh_pick();
        assert!(FRESH_SEEDS.contains(&seed));
        assert!(offset < 80);
    }

    #[test]
    fn search_rows_limit_stays_compact() {
        assert!((2..=8).contains(&search_rows_limit()));
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn chat_key_edits_submits_and_quits() {
        let mut input = ChatInput::default();
        assert_eq!(
            chat_key(&mut input, key(KeyCode::Char('/'))),
            ChatAction::Redraw
        );
        chat_key(&mut input, key(KeyCode::Char('p')));
        assert_eq!(input.text, "/p");
        chat_key(&mut input, key(KeyCode::Backspace));
        assert_eq!(input.text, "/");
        assert_eq!(
            chat_key(&mut input, key(KeyCode::Enter)),
            ChatAction::Submit("/".into())
        );
        assert_eq!(input.text, "", "buffer clears after submit");
        input.set("abc".into());
        chat_key(&mut input, key(KeyCode::Esc));
        assert_eq!(input.text, "", "Esc clears the input");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(chat_key(&mut input, ctrl_c), ChatAction::Quit);
        assert_eq!(input.text, "", "Ctrl-C must not type a 'c'");
    }

    #[test]
    fn chat_input_cursor_movement_and_editing() {
        let mut input = ChatInput::default();
        for c in "hello world".chars() {
            input.push(c);
        }
        assert_eq!(input.cursor, 11);
        input.home();
        input.push('>');
        assert_eq!(input.text, ">hello world");
        input.end();
        input.backspace();
        assert_eq!(input.text, ">hello worl");
        input.home();
        input.delete();
        assert_eq!(input.text, "hello worl");
        input.end();
        input.delete_word();
        assert_eq!(input.text, "hello ");
        input.kill_before();
        assert_eq!(input.text, "");
        input.set("abc def".into());
        input.home();
        input.right();
        input.kill_after();
        assert_eq!(input.text, "a");
    }

    #[test]
    fn ctrl_keys_move_and_kill() {
        let mut input = ChatInput::default();
        input.set("one two".into());
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let ctrl_e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL);
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        chat_key(&mut input, ctrl_a);
        assert_eq!(input.cursor, 0);
        chat_key(&mut input, ctrl_e);
        assert_eq!(input.cursor, input.text.len());
        chat_key(&mut input, ctrl_w);
        assert_eq!(input.text, "one ");
        chat_key(&mut input, ctrl_u);
        assert_eq!(input.text, "");
    }

    #[test]
    fn tail_fit_keeps_the_tail_with_ellipsis() {
        assert_eq!(tail_fit("short", 10), "short");
        let cut = tail_fit("abcdefghij", 5);
        assert_eq!(display_width(&cut), 5);
        assert!(cut.starts_with('…'));
        assert!(cut.ends_with('j'));
    }

    #[test]
    fn at_command_rewrites_handles_and_kinds() {
        assert_eq!(at_command("@nujabes").as_deref(), Some("profile nujabes"));
        assert_eq!(
            at_command("@nujabes likes").as_deref(),
            Some("likes nujabes")
        );
        assert_eq!(
            at_command("@nujabes followers").as_deref(),
            Some("followers nujabes")
        );
        assert_eq!(
            at_command("@nujabes following").as_deref(),
            Some("following nujabes")
        );
        assert_eq!(
            at_command("@nujabes tracks").as_deref(),
            Some("tracks nujabes")
        );
        assert_eq!(at_command("@nujabes top").as_deref(), Some("top nujabes"));
        assert_eq!(
            at_command("@nujabes albums").as_deref(),
            Some("albums nujabes")
        );
        assert_eq!(
            at_command("@nujabes spotlight").as_deref(),
            Some("spotlight nujabes")
        );
        assert_eq!(at_command("nujabes"), None);
        assert_eq!(at_command("@"), None);
    }

    #[test]
    fn search_filter_tokens_parse_and_unknown_tokens_stay_in_query() {
        let (query, filters) =
            parse_search_filters("lofi beats genre:techno duration:long after:last_month sort:hot")
                .unwrap();
        assert_eq!(query, "lofi beats");
        assert_eq!(filters.genre.as_deref(), Some("techno"));
        assert_eq!(filters.duration.as_deref(), Some("long"));
        assert_eq!(filters.created_at.as_deref(), Some("last_month"));
        assert_eq!(filters.sort.as_deref(), Some("hot"));

        // Unknown key:value tokens are query words, not filters.
        let (query, filters) = parse_search_filters("luv(sic): part 2").unwrap();
        assert_eq!(query, "luv(sic): part 2");
        assert!(filters.is_empty());

        // Aliases.
        let (_, filters) = parse_search_filters("house after:week license:share").unwrap();
        assert_eq!(filters.created_at.as_deref(), Some("last_week"));
        assert_eq!(filters.license.as_deref(), Some("to_share"));

        // Bad values are rejected with a friendly message.
        assert!(parse_search_filters("house duration:huge").is_err());
        assert!(parse_search_filters("house after:").is_err());
        assert!(parse_search_filters("house sort:weird").is_err());
    }

    #[test]
    fn search_filter_parser_accepts_every_documented_value() {
        for value in ["short", "medium", "long"] {
            let (_, filters) = parse_search_filters(&format!("x duration:{value}")).unwrap();
            assert_eq!(filters.duration.as_deref(), Some(value));
        }
        for value in ["last_day", "last_week", "last_month", "last_year"] {
            let (_, filters) = parse_search_filters(&format!("x after:{value}")).unwrap();
            assert_eq!(filters.created_at.as_deref(), Some(value));
        }
        for value in ["newest", "hot", "relevance"] {
            let (_, filters) = parse_search_filters(&format!("x sort:{value}")).unwrap();
            assert!(filters.sort.is_some(), "sort:{value}");
        }
    }

    #[test]
    fn users_view_lists_handles_and_followers() {
        let users = vec![
            User {
                id: 1,
                username: "Nujabes".into(),
                permalink: Some("nujabes".into()),
                followers_count: Some(5072),
                verified: Some(true),
                ..Default::default()
            },
            User {
                id: 2,
                username: "nujabesmusic".into(),
                followers_count: Some(1),
                ..Default::default()
            },
        ];
        let (rendered, count) = users_view(&plain_theme(), "followers", &users, 0, 80, 0);
        assert!(rendered.contains("Nujabes ✓"), "{rendered}");
        assert!(rendered.contains("@nujabes · 5.1k followers"), "{rendered}");
        assert!(
            rendered.contains("@nujabesmusic · 1 follower"),
            "{rendered}"
        );
        assert!(rendered.contains("Esc back"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn fmt_count_compacts() {
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1500), "1.5k");
        assert_eq!(fmt_count(2_100_000), "2.1M");
    }

    #[test]
    fn history_to_tracks_dedupes_orders_and_caps() {
        let entry = |id: u64, title: &str, dur: Option<u64>| crate::session::HistoryEntry {
            id,
            title: title.into(),
            artist: "artist".into(),
            played_at: 0,
            duration: dur,
        };
        // Most recent first; id 2 repeats later and must be dropped.
        let history = vec![
            entry(2, "newest", Some(120_000)),
            entry(1, "older", None),
            entry(2, "newest again", Some(999)),
            entry(3, "third", Some(60_000)),
        ];
        let tracks = history_to_tracks(&history, 10);
        assert_eq!(tracks.len(), 3, "duplicate id dropped");
        assert_eq!(tracks[0].id, 2);
        assert_eq!(tracks[0].title, "newest", "first occurrence kept");
        assert_eq!(tracks[0].duration, Some(120_000));
        assert_eq!(tracks[1].id, 1);
        assert_eq!(tracks[2].id, 3);
        // Limit is respected.
        assert_eq!(history_to_tracks(&history, 2).len(), 2);
        assert!(history_to_tracks(&[], 5).is_empty());
    }

    #[test]
    fn window_title_reflects_playback_state() {
        let mut snapshot = PlayerSnapshot {
            now_playing: Some(track("lady brown", "Nujabes", 198)),
            playing: true,
            ..Default::default()
        };
        assert_eq!(window_title(&snapshot), "▶ lady brown — Nujabes");
        snapshot.paused = true;
        assert_eq!(window_title(&snapshot), "⏸ lady brown — Nujabes");
        snapshot.now_playing = None;
        assert_eq!(window_title(&snapshot), "soundcli");
    }

    #[test]
    fn wrap_text_wraps_and_caps() {
        let lines = wrap_text("hello world this is a long sentence", 10, 3);
        assert!(!lines.is_empty());
        assert!(lines.len() <= 3);
        for line in &lines {
            assert!(display_width(line) <= 10, "line too wide: {line:?}");
        }
    }

    #[test]
    fn track_info_view_shows_metadata() {
        let mut t = track("lady brown", "Nujabes", 198);
        t.genre = Some("Hip-hop/Rap".into());
        t.playback_count = Some(1500);
        t.likes_count = Some(212);
        t.created_at = Some("2026-07-31T11:31:34Z".into());
        t.tag_list = Some("lofi chill".into());
        t.description = Some("A smooth beat for late nights.".into());
        let (rendered, count) = track_info_view(&plain_theme(), &t, 80);
        assert!(rendered.contains("lady brown"));
        assert!(rendered.contains("Hip-hop/Rap"));
        assert!(rendered.contains("1.5k plays"));
        assert!(rendered.contains("212 likes"));
        assert!(rendered.contains("uploaded 2026-07-31"));
        assert!(rendered.contains("#lofi"));
        assert!(rendered.contains("A smooth beat"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn comments_view_lists_comments() {
        let comments = vec![
            Comment {
                id: 1,
                body: "niche".into(),
                timestamp: Some(77_000),
                user: Some(User {
                    id: 9,
                    username: "fan".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Comment {
                id: 2,
                body: "great track".into(),
                ..Default::default()
            },
        ];
        let (rendered, count) = comments_view(&plain_theme(), "comments", &comments, 0, 80, 0);
        assert!(rendered.contains("@fan"));
        assert!(rendered.contains("1:17"));
        assert!(rendered.contains("great track"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn track_matches_all_query_words() {
        let t = track("lady brown", "Nujabes", 198);
        assert!(track_matches(&t, "lady"));
        assert!(track_matches(&t, "NUJABES"));
        assert!(track_matches(&t, "lady nujabes"));
        assert!(!track_matches(&t, "lady missing"));
    }

    #[test]
    fn search_bar_line_shows_query_and_hint() {
        let theme = plain_theme();
        let width = 60;
        let empty = search_bar_line(&theme, "", width);
        assert!(empty.contains("search SoundCloud…"));
        assert!(empty.contains('›'));
        let typed = search_bar_line(&theme, "nujabes", width);
        assert!(typed.contains("nujabes"));
        for line in [empty, typed] {
            assert_eq!(line.trim_end_matches('\n').chars().count(), width);
            assert!(!line.contains("\x1b["));
        }
    }

    #[test]
    fn search_panel_renders_bar_rows_and_status() {
        let theme = plain_theme();
        let width = 80;
        let rows = vec![TrackRow {
            track: track("lady brown", "Nujabes", 198),
            skip: None,
        }];
        let (panel, count) = search_panel(&theme, "nujabes", &rows, width, None, None, None);
        assert!(panel.contains("search"));
        assert!(panel.contains("nujabes"));
        assert!(panel.contains(&format!("{BULLET}  lady brown")));
        assert_eq!(count, 4, "top + bar + 1 row + bottom");
        assert_uniform_width(&panel);

        let (status_panel, status_count) =
            search_panel(&theme, "x", &[], width, None, Some("searching…"), None);
        assert!(status_panel.contains("searching…"));
        assert_eq!(status_count, 4, "top + bar + message + bottom");
        assert_uniform_width(&status_panel);
    }

    #[test]
    fn merge_entries_dedupes_against_base() {
        let base = classify_entries(vec![track("lady brown", "Nujabes", 198)]);
        let extra = classify_entries(vec![
            track("lady brown", "Nujabes", 198),
            track("feather", "NujabesMusic", 175),
        ]);
        let merged = merge_entries(&base, extra);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].track.title, "feather");
    }

    #[test]
    fn banner_keeps_the_logo_on_nine_lines() {
        let auth = AuthToken {
            username: Some("you".into()),
            ..Default::default()
        };
        let rendered = banner(&plain_theme(), Some(&auth));
        assert!(rendered.contains("███████"), "logo must survive");
        assert!(rendered.contains("@you"));
        assert!(rendered.contains("soundcloud, in your terminal"));
        assert_eq!(rendered.lines().count(), 9, "compact banner");
        assert!(!rendered.contains("\x1b["));

        let anonymous = banner(&plain_theme(), None);
        assert!(anonymous.contains("`login` to sign in"));
        assert_eq!(anonymous.lines().count(), 9);
    }

    #[test]
    fn soundcli_logo_is_six_block_rows() {
        let logo = soundcli_logo();
        assert_eq!(logo.len(), 6);
        for line in &logo {
            assert!(
                line.chars().any(|c| "█╗╝═║╔╚".contains(c)),
                "each row is block letters: {line}"
            );
        }
        // Wide enough to read "soundcli", but still fits a normal terminal.
        let width = logo.iter().map(|l| display_width(l)).max().unwrap_or(0);
        assert!(width >= 50, "logo too narrow: {width}");
        assert!(width <= 120, "logo too wide: {width}");
        // The banner embeds the logo.
        let rendered = banner(&plain_theme(), None);
        assert!(rendered.contains(&logo[0]));
    }

    #[test]
    fn account_view_anonymous_shows_free_and_locked() {
        let rendered = account_view(&plain_theme(), None);
        assert!(rendered.contains("anonymous"));
        assert!(rendered.contains("search"), "free features listed");
        assert!(rendered.contains("sign in to unlock"));
        assert!(rendered.contains("your likes"));
        assert!(rendered.contains("`login`"));
        assert!(rendered.contains("Pro"), "pro editing noted");
        assert!(!rendered.contains("\x1b["));
    }

    #[test]
    fn account_view_signed_in_unlocks_personal() {
        let auth = AuthToken {
            username: Some("you".into()),
            ..Default::default()
        };
        let rendered = account_view(&plain_theme(), Some(&auth));
        assert!(rendered.contains("@you"));
        assert!(rendered.contains("signed in"));
        assert!(rendered.contains("your likes"));
        // Personal features are unlocked (✓), not behind the sign-in lock line.
        assert!(!rendered.contains("sign in to unlock"));
        assert!(rendered.contains("needs Pro"), "editing still pro-gated");
    }

    #[test]
    fn theme_list_shows_every_preset_and_marks_active() {
        let rendered = theme_list(&plain_theme());
        for preset in PRESETS {
            assert!(rendered.contains(preset.name), "missing {}", preset.name);
        }
        assert_eq!(rendered.matches('●').count(), 1, "one active marker");
        assert!(!rendered.contains("\x1b["));
        assert!(rendered.contains("██████████"), "palette swatches missing");
        let widths: std::collections::BTreeSet<usize> =
            rendered.lines().map(display_width).collect();
        assert_eq!(widths.len(), 1, "theme rows share one width: {widths:?}");
        let active = rendered.lines().find(|line| line.contains('●')).unwrap();
        assert!(active.contains("soundcloud"), "default theme is active");

        let nord = Theme {
            name: "nord",
            ..plain_theme()
        };
        let rendered = theme_list(&nord);
        let active = rendered.lines().find(|line| line.contains('●')).unwrap();
        assert!(active.contains("nord"), "marker follows the active theme");
    }

    fn toggle_rows(items: &[(&str, bool)]) -> Vec<SettingRow> {
        items
            .iter()
            .map(|(label, on)| SettingRow::Toggle {
                label: label.to_string(),
                on: *on,
            })
            .collect()
    }

    #[test]
    fn settings_view_renders_toggles_and_fits_width() {
        let items = toggle_rows(&[
            ("Bottom player bar", true),
            ("Live suggestions", false),
            ("Shimmer animation", true),
        ]);
        let (rendered, count) = settings_view(&plain_theme(), &items, 1, 80, 0);
        assert!(rendered.contains("settings"));
        assert!(rendered.contains("Bottom player bar"));
        assert!(rendered.contains("[on ]"));
        assert!(rendered.contains("[off]"));
        assert!(rendered.contains("Esc back"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn settings_view_renders_new_toggles_and_fits_width() {
        // The full panel as the settings page builds it: every toggle row.
        let items = toggle_rows(&[
            ("Bottom player bar", true),
            ("Live suggestions", true),
            ("Shimmer animation", true),
            ("Cover art in views", true),
            ("Auto radio extend", true),
        ]);
        let (rendered, count) = settings_view(&plain_theme(), &items, 0, 80, 0);
        for label in items.iter().map(|row| row.label()) {
            assert!(rendered.contains(label), "missing row: {label}");
        }
        assert_eq!(
            rendered.matches("[on ]").count(),
            items.len(),
            "every toggle shows on"
        );
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
        // Off states render too.
        let items = toggle_rows(&[("Cover art in views", false), ("Auto radio extend", false)]);
        let (rendered, _) = settings_view(&plain_theme(), &items, 0, 60, 0);
        assert_eq!(rendered.matches("[off]").count(), items.len());
        assert_single_width(&rendered);
    }

    #[test]
    fn settings_view_renders_value_rows_aligned_and_fits_width() {
        let rows = vec![
            SettingRow::Toggle {
                label: "Bottom player bar".into(),
                on: true,
            },
            SettingRow::Value {
                label: "History length".into(),
                value: 50,
            },
            SettingRow::Value {
                label: "History length".into(),
                value: 250,
            },
        ];
        let (rendered, count) = settings_view(&plain_theme(), &rows, 1, 80, 0);
        assert!(rendered.contains("History length"));
        assert!(
            rendered.contains("[ 50]"),
            "value box is 5 cols like a switch"
        );
        assert!(rendered.contains("[250]"));
        assert_eq!(count, rendered.lines().count());
        assert_single_width(&rendered);
        // The frame survives a narrow terminal.
        let (rendered, _) = settings_view(&plain_theme(), &rows, 0, 60, 0);
        assert_single_width(&rendered);
        let (rendered, _) = settings_view(&plain_theme(), &rows, 0, 40, 0);
        assert_single_width(&rendered);
    }

    #[test]
    fn value_spec_helpers_clamp_cycle_and_sanitize() {
        use crate::session::HISTORY_CAP;
        // sanitize: unset / garbage falls back to the first preset.
        assert_eq!(sanitize_history_cap(None), HISTORY_CAP);
        assert_eq!(sanitize_history_cap(Some(0)), HISTORY_CAP);
        assert_eq!(sanitize_history_cap(Some(9999)), HISTORY_CAP);
        assert_eq!(sanitize_history_cap(Some(100)), 100);
        // step: ±step with clamping at both ends.
        assert_eq!(step_value(&HISTORY_CAP_SPEC, 50, 1), 55);
        assert_eq!(step_value(&HISTORY_CAP_SPEC, 50, -1), 45);
        assert_eq!(
            step_value(&HISTORY_CAP_SPEC, 10, -5),
            10,
            "clamps at the minimum"
        );
        assert_eq!(
            step_value(&HISTORY_CAP_SPEC, 500, 5),
            500,
            "clamps at the maximum"
        );
        // Enter cycles presets: between-presets snaps up, max wraps to min.
        assert_eq!(next_preset(&HISTORY_CAP_SPEC, 50), 100);
        assert_eq!(next_preset(&HISTORY_CAP_SPEC, 35), 50);
        assert_eq!(
            next_preset(&HISTORY_CAP_SPEC, 500),
            10,
            "wraps back to the smallest"
        );
        assert_eq!(next_preset(&HISTORY_CAP_SPEC, 10), 25);
    }

    #[test]
    fn search_limit_spec_helpers_clamp_cycle_and_sanitize() {
        // The search row: 10-50 results, steps of 5, presets 10/25/40/50.
        assert_eq!(
            sanitize_value(&SEARCH_LIMIT_SPEC, None),
            25,
            "default fetch"
        );
        assert_eq!(
            sanitize_value(&SEARCH_LIMIT_SPEC, Some(999)),
            25,
            "out of range"
        );
        assert_eq!(sanitize_value(&SEARCH_LIMIT_SPEC, Some(40)), 40);
        assert_eq!(step_value(&SEARCH_LIMIT_SPEC, 25, 1), 30);
        assert_eq!(step_value(&SEARCH_LIMIT_SPEC, 10, -9), 10, "clamps at min");
        assert_eq!(step_value(&SEARCH_LIMIT_SPEC, 50, 9), 50, "clamps at max");
        assert_eq!(next_preset(&SEARCH_LIMIT_SPEC, 25), 40);
        assert_eq!(
            next_preset(&SEARCH_LIMIT_SPEC, 30),
            40,
            "snaps up from between"
        );
        assert_eq!(next_preset(&SEARCH_LIMIT_SPEC, 50), 10, "wraps to first");
    }

    #[test]
    fn volume_spec_helpers_clamp_cycle_and_sanitize() {
        // The volume row: 0-130, steps of 5, presets 25/50/75/100.
        assert_eq!(sanitize_value(&VOLUME_SPEC, None), 50, "player default");
        assert_eq!(sanitize_value(&VOLUME_SPEC, Some(200)), 50, "out of range");
        assert_eq!(sanitize_value(&VOLUME_SPEC, Some(33)), 33, "in range stays");
        assert_eq!(step_value(&VOLUME_SPEC, 33, 1), 38);
        assert_eq!(step_value(&VOLUME_SPEC, 0, -5), 0, "clamps at silence");
        assert_eq!(step_value(&VOLUME_SPEC, 130, 5), 130, "clamps at max");
        assert_eq!(next_preset(&VOLUME_SPEC, 33), 50);
        assert_eq!(next_preset(&VOLUME_SPEC, 100), 25, "wraps to the first");
    }

    #[test]
    fn themes_view_lists_presets_and_marks_active() {
        let (rendered, count) = themes_view(&plain_theme(), "soundcloud", 0, 80, 0);
        for preset in PRESETS {
            assert!(rendered.contains(preset.name), "missing {}", preset.name);
        }
        assert!(rendered.contains("(active)"));
        assert!(rendered.contains("Esc cancel"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
        // Every row carries a swatch made of the preset's five palette colors.
        assert!(rendered.contains("██████████"), "palette swatches missing");
    }

    #[test]
    fn themes_view_paints_each_preset_with_its_own_palette() {
        let nord = Theme::named("nord").unwrap();
        let (rendered, _) = themes_view(&nord, "nord", 2, 90, 0);
        for preset in PRESETS {
            let accent = format!(
                "\x1b[38;2;{};{};{}m",
                preset.accent.r, preset.accent.g, preset.accent.b
            );
            assert!(
                rendered.contains(&accent),
                "{} accent missing from the picker swatches",
                preset.name
            );
        }
        // The preview theme paints the frame (the shimmered title is built
        // from nord's accent); the plain-theme variant stays ANSI-free.
        assert!(rendered.contains("\x1b["));
        let (plain, _) = themes_view(&plain_theme(), "nord", 2, 90, 0);
        assert!(!plain.contains("\x1b["));
        assert_single_width(&plain);
        // Colored rows still have the same visible width as the frame.
        assert_single_width(&strip_ansi(&rendered));
    }

    #[test]
    fn preview_theme_keeps_the_color_setting() {
        let every = preview_theme(0, true).unwrap();
        assert!(every.enabled);
        let p = preview_theme(0, false).unwrap();
        assert!(
            !p.enabled,
            "no-color output must stay plain while previewing"
        );
        assert!(preview_theme(99, true).is_none());
    }

    #[test]
    fn track_list_view_marks_current_and_fits_width() {
        let tracks = vec![
            track("lady brown", "Nujabes", 198),
            track("feather", "Nujabes", 175),
        ];
        let current = Some(tracks[0].id);
        let (rendered, count) =
            track_list_view(&plain_theme(), "queue", &tracks, 0, current, 80, 0, true);
        assert!(rendered.contains("queue"));
        assert!(rendered.contains("lady brown"));
        assert!(rendered.contains('▶'), "current track marked");
        assert!(rendered.contains("Esc back"));
        assert!(rendered.contains("d remove"), "remove hint");
        assert!(rendered.contains("c clear"), "clear hint");
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn playlists_view_lists_titles_and_counts() {
        let playlists = vec![
            Playlist {
                id: 1,
                title: "late night".into(),
                track_count: Some(12),
                ..Default::default()
            },
            Playlist {
                id: 2,
                title: "focus".into(),
                track_count: Some(8),
                ..Default::default()
            },
        ];
        let (rendered, count) = playlists_view(&plain_theme(), &playlists, 0, 80, 0);
        assert!(rendered.contains("late night"));
        assert!(rendered.contains("12 tracks"));
        assert!(rendered.contains("Esc back"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn history_view_lists_entries() {
        let history = vec![crate::session::HistoryEntry {
            id: 1,
            title: "lady brown".into(),
            artist: "Nujabes".into(),
            played_at: 0,
            duration: None,
        }];
        let (rendered, count) = history_view(&plain_theme(), &history, 0, 80, 0);
        assert!(rendered.contains("lady brown"));
        assert!(rendered.contains("Nujabes"));
        assert!(rendered.contains("Esc back"));
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    fn sample_profile() -> Profile {
        let user = User {
            id: 1,
            username: "Nova".into(),
            permalink: Some("night-owl-77".into()),
            followers_count: Some(5072),
            followings_count: Some(12),
            track_count: Some(17),
            verified: Some(true),
            city: Some("Berlin".into()),
            country_code: Some("DE".into()),
            description: Some("beats\n\nand \x1b[31mmore\nthird line".into()),
            ..Default::default()
        };
        let playlist = Playlist {
            id: 9,
            title: "late night".into(),
            track_count: Some(14),
            ..Default::default()
        };
        Profile {
            user,
            tabs: vec![
                ProfileTabData::tracks(
                    "popular",
                    None,
                    vec![
                        track("lady brown", "Nujabes", 198),
                        track("feather", "Nujabes", 175),
                    ],
                ),
                ProfileTabData::playlists("playlists", Some(1), vec![playlist]),
                ProfileTabData::playlists("albums", None, Vec::new()),
            ],
            avatar: None,
            banner: None,
        }
    }

    fn sample_view(tab: usize) -> ProfileView {
        ProfileView {
            tab,
            selected: 0,
            layout: ProfileLayout {
                art_rows: 0,
                bio_rows: 2,
                list_rows: 6,
            },
            current: None,
            tick: 0,
        }
    }

    #[test]
    fn profile_view_shows_the_header_stats_tabs_and_rows() {
        let profile = sample_profile();
        let (rendered, count) = profile_view(&plain_theme(), &profile, &[], &sample_view(0), 80);
        assert!(rendered.contains("@night-owl-77"), "{rendered}");
        assert!(rendered.contains("Nova ✓"), "{rendered}");
        assert!(rendered.contains("Berlin, DE"), "{rendered}");
        assert!(
            rendered.contains("5.1k followers · 12 following · 17 tracks"),
            "{rendered}"
        );
        assert!(rendered.contains("beats"), "bio");
        assert!(
            rendered.contains("and more"),
            "bio escapes stripped: {rendered}"
        );
        assert!(!rendered.contains("third line"), "bio capped at bio_rows");
        assert!(rendered.contains("popular"));
        assert!(rendered.contains("playlists 1"));
        assert!(rendered.contains("lady brown — Nujabes"));
        assert!(rendered.contains("━"), "active tab underline");
        assert_eq!(count, rendered.lines().count());
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn profile_tabs_keep_one_height_and_box_their_empty_state() {
        let profile = sample_profile();
        let theme = plain_theme();
        let (popular, popular_rows) = profile_view(&theme, &profile, &[], &sample_view(0), 80);
        let (lists, list_rows) = profile_view(&theme, &profile, &[], &sample_view(1), 80);
        let (empty, empty_rows) = profile_view(&theme, &profile, &[], &sample_view(2), 80);
        assert!(lists.contains("late night"));
        assert!(lists.contains("14 tracks"));
        assert!(empty.contains("no albums yet"), "{empty}");
        assert_eq!(
            popular_rows, list_rows,
            "switching tabs must not resize the page"
        );
        assert_eq!(popular_rows, empty_rows);
        assert_single_width(&popular);
        assert_single_width(&empty);
    }

    #[test]
    fn profile_tabs_fall_back_to_arrows_when_narrow() {
        let mut profile = sample_profile();
        for label in ["tracks", "likes", "history"] {
            profile
                .tabs
                .push(ProfileTabData::tracks(label, Some(1234), Vec::new()));
        }
        let [row, _] = profile_tabs(&plain_theme(), &profile, 1, 38);
        assert!(row.contains("‹ playlists ›"), "{row}");
        assert!(row.contains("2/6"), "{row}");
    }

    #[test]
    fn profile_banner_puts_the_avatar_and_name_over_the_banner() {
        use image::{DynamicImage, Rgb, RgbImage};
        let mut profile = sample_profile();
        profile.avatar = Some(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            40,
            40,
            Rgb([250, 120, 30]),
        )));
        profile.banner = Some(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            400,
            80,
            Rgb([30, 60, 200]),
        )));
        let rows = profile_banner(&plain_theme(), &profile, 60, 8);
        assert_eq!(rows.len(), 8);
        for row in &rows {
            assert_eq!(display_width(row), 60, "{row:?}");
        }
        assert!(rows[1].contains(" Nova ✓ "), "{rows:#?}");
        assert!(rows[2].contains(" @night-owl-77 "), "{rows:#?}");
        assert!(rows[3].contains(" Berlin, DE "), "{rows:#?}");
        // Colored, it is truecolor art; no images, no banner.
        let theme = Theme::named("soundcloud").unwrap();
        assert!(profile_banner(&theme, &profile, 60, 8)[0].contains("\x1b[38;2;"));
        profile.avatar = None;
        profile.banner = None;
        assert!(profile_banner(&theme, &profile, 60, 8).is_empty());
    }

    #[test]
    fn profile_layout_shrinks_the_banner_before_the_list() {
        let tall = profile_layout(44, true, 2);
        assert_eq!((tall.art_rows, tall.bio_rows), (10, 2));
        assert!(tall.list_rows >= 5);
        let short = profile_layout(20, true, 2);
        assert!(short.art_rows < 10, "{short:?}");
        assert!(short.list_rows >= 5, "{short:?}");
        assert_eq!(profile_layout(40, false, 2).art_rows, 0);
        // Tiny terminals still get a row.
        assert!(profile_layout(8, true, 2).list_rows >= 1);
    }

    #[test]
    fn clean_text_strips_escapes_and_controls() {
        assert_eq!(clean_text("and \x1b[31mmore\x1b[0m"), "and more");
        assert_eq!(
            clean_text("\x1b]8;;http://x\x07link\x1b]8;;\x1b\\ ok"),
            "link ok"
        );
        assert_eq!(clean_text(" tab\there\u{7} "), "tabhere");
    }

    #[test]
    fn users_are_found_by_their_link_handle_not_their_display_name() {
        let user = |name: &str, permalink: &str| User {
            username: name.into(),
            permalink: Some(permalink.into()),
            ..Default::default()
        };
        // Both are called “Nova”; only one is soundcloud.com/night-owl-77.
        let found = pick_user(
            vec![user("Nova", "nova"), user("Nova", "night-owl-77")],
            "night-owl-77",
        );
        assert_eq!(
            found.and_then(|u| u.permalink).as_deref(),
            Some("night-owl-77")
        );
        let found = pick_user(vec![user("someone", "x"), user("Nova", "nova")], "Nova");
        assert_eq!(found.and_then(|u| u.permalink).as_deref(), Some("nova"));
        assert_eq!(user_handle(&user("Nova", "night-owl-77")), "night-owl-77");
        let no_permalink = User {
            username: "Nova".into(),
            ..Default::default()
        };
        assert_eq!(user_handle(&no_permalink), "Nova");

        assert_eq!(profile_handle(" @night-owl-77 "), "night-owl-77");
        assert_eq!(
            profile_handle("https://soundcloud.com/night-owl-77/likes?x=1"),
            "night-owl-77"
        );
        assert!(is_permalink("night-owl-77"));
        assert!(is_permalink("dj-shadow_2"));
        assert!(!is_permalink("lo fi beats"));
    }

    #[test]
    fn user_header_url_extracts_visuals() {
        let mut user = User {
            id: 1,
            ..Default::default()
        };
        assert_eq!(user.header_url(), None);
        // Real shape: { "enabled": true, "visuals": [{ "visual_url": … }] }.
        user.visuals = serde_json::json!({
            "enabled": true,
            "visuals": [{ "urn": "soundcloud:visuals:1", "visual_url": "https://i.sndcdn.com/visuals-1.jpg" }]
        });
        assert_eq!(
            user.header_url(),
            Some("https://i.sndcdn.com/visuals-1.jpg")
        );
        user.visuals = serde_json::Value::Null;
        assert_eq!(user.header_url(), None, "null visuals is handled");
    }

    #[test]
    fn settings_view_has_theme_shortcut_row() {
        let items = toggle_rows(&[("Bottom player bar", true)]);
        let (rendered, _) = settings_view(&plain_theme(), &items, 1, 80, 0);
        assert!(rendered.contains("Color theme:"));
        assert!(rendered.contains("soundcloud"));
        assert_single_width(&rendered);
    }

    #[test]
    fn theme_names_match_presets() {
        let names = theme_names();
        assert_eq!(names.len(), PRESETS.len());
        assert!(names.contains(&"soundcloud"));
        assert!(names.contains(&"mono"));
    }

    #[test]
    fn live_key_maps_controls() {
        assert_eq!(live_key(key(KeyCode::Char(' '))), LiveAction::TogglePause);
        assert_eq!(live_key(key(KeyCode::Char('p'))), LiveAction::TogglePause);
        assert_eq!(live_key(key(KeyCode::Char('n'))), LiveAction::Next);
        assert_eq!(live_key(key(KeyCode::Char('b'))), LiveAction::Prev);
        assert_eq!(live_key(key(KeyCode::Left)), LiveAction::Seek(-5.0));
        assert_eq!(live_key(key(KeyCode::Right)), LiveAction::Seek(5.0));
        assert_eq!(live_key(key(KeyCode::Up)), LiveAction::Volume(5.0));
        assert_eq!(live_key(key(KeyCode::Down)), LiveAction::Volume(-5.0));
        assert_eq!(live_key(key(KeyCode::Char('q'))), LiveAction::Exit);
        assert_eq!(live_key(key(KeyCode::Esc)), LiveAction::Exit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(live_key(ctrl_c), LiveAction::Exit);
        assert_eq!(live_key(key(KeyCode::Char('z'))), LiveAction::None);
    }

    #[test]
    fn bar_heights_stay_in_range_and_follow_volume() {
        let n = 32;
        let loud = bar_heights(10, n, 100.0);
        let quiet = bar_heights(10, n, 30.0);
        assert_eq!(loud.len(), n);
        assert!(loud.iter().all(|&h| h <= 7));
        assert!(quiet.iter().all(|&h| h <= 7));
        let sum = |v: &Vec<usize>| v.iter().sum::<usize>();
        assert!(sum(&loud) > sum(&quiet), "louder volume → taller bars");
        // Deterministic for a given frame.
        assert_eq!(loud, bar_heights(10, n, 100.0));
    }

    #[test]
    fn live_view_renders_track_bars_and_status() {
        let snapshot = PlayerSnapshot {
            now_playing: Some(track("lady brown", "Nujabes", 198)),
            playing: true,
            paused: false,
            position: 72.0,
            duration: 198.0,
            volume: 50.0,
            queue_index: Some(2),
            queue: vec![track("a", "x", 1), track("b", "y", 1), track("c", "z", 1)],
            ..Default::default()
        };
        let (rendered, count) = live_view(&plain_theme(), &snapshot, 5, 80, None, true);
        assert!(rendered.contains("lady brown"));
        assert!(rendered.contains("now playing"));
        assert!(rendered.contains("1:12 / 3:18"));
        assert!(rendered.contains("vol 50%"));
        assert!(rendered.contains("3/3"));
        assert!(rendered.contains("▶ playing"));
        assert!(
            rendered.contains('█') || rendered.contains('▄'),
            "level bars"
        );
        assert!(count >= 6);
        assert!(!rendered.contains("\x1b["));
        assert_single_width(&rendered);
    }

    #[test]
    fn live_view_handles_nothing_playing() {
        let (rendered, _) = live_view(
            &plain_theme(),
            &PlayerSnapshot::default(),
            0,
            80,
            None,
            true,
        );
        assert!(rendered.contains("nothing playing"));
        assert_single_width(&rendered);
    }

    #[test]
    fn live_view_places_cover_beside_info() {
        let snapshot = PlayerSnapshot {
            now_playing: Some(track("lady brown", "Nujabes", 198)),
            playing: true,
            position: 72.0,
            duration: 198.0,
            volume: 50.0,
            ..Default::default()
        };
        let cover = art::RenderedCover {
            lines: vec!["#".repeat(10); 5],
            cols: 10,
            rows: 5,
        };
        let (rendered, count) = live_view(&plain_theme(), &snapshot, 5, 80, Some(&cover), true);
        assert!(rendered.contains("##########"), "cover appears");
        assert!(rendered.contains("lady brown"), "info still appears");
        assert!(count >= 7, "box grows to fit the cover");
        assert_single_width(&rendered);
    }

    #[test]
    fn fmt_ago_buckets() {
        assert_eq!(fmt_ago(5), "just now");
        assert_eq!(fmt_ago(120), "2m ago");
        assert_eq!(fmt_ago(7200), "2h ago");
        assert_eq!(fmt_ago(172800), "2d ago");
    }

    #[test]
    fn modes_label_reflects_shuffle_and_repeat() {
        let mut snapshot = PlayerSnapshot::default();
        assert_eq!(modes_label(&snapshot), "");
        snapshot.shuffle = true;
        assert!(modes_label(&snapshot).contains("shuffle"));
        snapshot.repeat = RepeatMode::One;
        let label = modes_label(&snapshot);
        assert!(label.contains("shuffle") && label.contains("one"));
        snapshot.shuffle = false;
        snapshot.repeat = RepeatMode::All;
        assert!(modes_label(&snapshot).contains("all"));
    }
}
