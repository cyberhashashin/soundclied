//! The interactive front end: a Claude Code-style, full-screen transcript
//! with a pinned prompt, a `/` command menu, live suggestions and a
//! clickable player bar.
//!
//! One task owns the terminal. Commands never print: they append items to
//! the shared transcript ([`UiState`]), and the [`App`] loop composes a whole
//! frame from that state, the prompt and the player snapshot, then writes
//! only the rows that changed. Every clickable thing on screen is marked by
//! its renderer with [`tui::hit`], so a mouse event resolves to a concrete
//! [`Action`] — the track, playlist or user that row showed when it was
//! drawn, not "row 3 of whatever list is current now".
//!
//! While a command runs, the loop keeps drawing (spinner, player bar) and
//! keeps reading input: typing and clicks queue up, Esc interrupts, and the
//! player controls act immediately. Full-screen pages (settings, queue,
//! profile, …) render through a [`Page`], which receives the events the
//! loop forwards to it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use tokio::sync::mpsc;

use super::*;
use crate::tui::{self, Highlight, Screen, SpanKind, bar, button, hit};

/// Most transcript items kept; older ones scroll away for good.
const MAX_ITEMS: usize = 600;
/// Most menu rows shown below the prompt at once.
const MENU_ROWS: usize = 8;
/// Frame period while idle / while a command runs.
const IDLE_FRAME: Duration = Duration::from_millis(50);
const BUSY_FRAME: Duration = Duration::from_millis(40);
/// Debounce before a typed query fetches suggestions.
const SUGGEST_DEBOUNCE: Duration = Duration::from_millis(220);
/// How long a toast stays above the prompt.
const TOAST_FOR: Duration = Duration::from_millis(2600);
/// Lines a wheel notch scrolls the transcript.
const WHEEL_LINES: usize = 3;

// ------------------------------------------------------------------ state

pub(super) type SharedUi = Arc<Mutex<UiState>>;

/// Lock the shared UI state, recovering from a poisoned lock (a panic in a
/// renderer must not take the whole interface down with it).
pub(super) fn lock(ui: &SharedUi) -> MutexGuard<'_, UiState> {
    ui.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Everything the frame is composed from, shared between the shell (which
/// appends output while commands run) and the [`App`] loop.
pub(super) struct UiState {
    items: Vec<Item>,
    /// First visible transcript line. A view opened with `begin_view` sets
    /// this to `0` (its top); `None` means follow the newest output (bottom).
    pinned: Option<usize>,
    /// Command name of the tab currently open (or last selected), shown
    /// highlighted in the pinned tab bar at the top of the screen.
    active_tab: String,
    input: ChatInput,
    history: Vec<String>,
    hist_idx: Option<usize>,
    status: Option<Status>,
    busy: Option<Instant>,
    toast: Option<(String, Instant)>,
    page: Option<PageSlot>,
    queue: VecDeque<Job>,
    menu: Menu,
    shortcuts: bool,
    quit_armed: Option<Instant>,
    hover: Option<(u16, u16)>,
    /// Clickable regions of the last frame.
    hits: Vec<Region>,
    /// Rows the page occupied in the last frame (wheel / click-outside).
    page_rows: Option<(u16, u16)>,
    /// Transcript rows in the last frame.
    transcript_rows: u16,
    /// Screen row where the transcript (below the tab bar) starts.
    transcript_start_row: u16,
    /// Set by `begin_view`: the next `push` starts a fresh view at row 0
    /// (and pins scrolling to its top) instead of appending below.
    top_next: bool,
    /// The tab and scroll position before `begin_view`, put back if the
    /// command printed nothing (it opened a page, or was interrupted), so
    /// the view under a closed page is still there.
    view_restore: Option<(String, Option<usize>)>,
    next_id: u64,
    /// The signed-in handle shown in the welcome header; `account_gen`
    /// changes with it so rendered blocks notice.
    account: Option<String>,
    account_gen: u64,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            pinned: None,
            active_tab: "home".to_string(),
            input: ChatInput::default(),
            history: Vec::new(),
            hist_idx: None,
            status: None,
            busy: None,
            toast: None,
            page: None,
            queue: VecDeque::new(),
            menu: Menu::default(),
            shortcuts: false,
            quit_armed: None,
            hover: None,
            hits: Vec::new(),
            page_rows: None,
            transcript_rows: 0,
            transcript_start_row: 1,
            top_next: false,
            view_restore: None,
            next_id: 0,
            account: None,
            account_gen: 0,
        }
    }
}

impl UiState {
    fn push(&mut self, item: Item) {
        if self.top_next {
            self.top_next = false;
            self.view_restore = None;
            self.items.clear();
            self.items.push(item);
            // Open at the view's top (Some(0)); scroll() handles following.
            self.pinned = Some(0);
            return;
        }
        self.items.push(item);
        if self.items.len() > MAX_ITEMS {
            let drop = self.items.len() - MAX_ITEMS;
            self.items.drain(..drop);
            // The pinned line index now points further down; follow instead
            // of jumping to unrelated content.
            self.pinned = None;
        }
    }

    fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// Append one transcript item.
pub(super) fn push(ui: &SharedUi, item: Item) {
    lock(ui).push(item);
}

/// Begin a new full view: the next item pushed replaces whatever is on
/// screen (rather than stacking below it) and opens at its top. Until then
/// the old view stays up, so a command that opens a page instead (settings,
/// queue, a profile…) leaves it in place; see [`end_view`].
pub(super) fn begin_view(ui: &SharedUi, tab: &str) {
    let mut state = lock(ui);
    if !state.top_next {
        state.view_restore = Some((state.active_tab.clone(), state.pinned));
    }
    state.top_next = true;
    state.menu.text.clear();
    state.menu.items.clear();
    state.menu.kind = MenuKind::None;
    state.active_tab = tab.to_string();
}

/// Show a short message above the prompt.
pub(super) fn toast(ui: &SharedUi, message: impl Into<String>) {
    lock(ui).toast(message);
}

/// Clear the transcript (the `clear` command / Ctrl-L).
/// Repaint the transcript's printed lines for a theme switch (rendered
/// blocks redraw by themselves: the theme is part of their cache key).
pub(super) fn retheme(ui: &SharedUi, from: &Theme, to: &Theme) {
    if from == to {
        return;
    }
    let mut state = lock(ui);
    for item in &mut state.items {
        if let Body::Lines(lines) = &mut item.body {
            for line in lines.iter_mut() {
                *line = crate::theme::recolor(line, from, to);
            }
        }
    }
}

/// Who is signed in (`None`: signed out), for the welcome header.
pub(super) fn set_account(ui: &SharedUi, account: Option<String>) {
    let mut state = lock(ui);
    if state.account != account {
        state.account = account;
        state.account_gen += 1;
    }
}

/// After a command: if it began a view but printed nothing, keep the old
/// view, its tab highlight and its scroll position.
pub(super) fn end_view(ui: &SharedUi) {
    let mut state = lock(ui);
    if !state.top_next {
        state.view_restore = None;
        return;
    }
    state.top_next = false;
    if let Some((tab, pinned)) = state.view_restore.take() {
        state.active_tab = tab;
        state.pinned = pinned;
    }
}

pub(super) fn set_active_tab(ui: &SharedUi, tab: &str) {
    lock(ui).active_tab = tab.to_string();
}

pub(super) fn clear(ui: &SharedUi) {
    let mut state = lock(ui);
    state.items.clear();
    state.pinned = None;
    state.top_next = false;
    state.view_restore = None;
    state.active_tab.clear();
}

struct Status {
    label: String,
    id: u64,
}

/// A spinner label shown above the prompt while a command works; cleared
/// when the guard drops (also when the command is interrupted).
pub(super) struct Busy {
    ui: Option<SharedUi>,
    id: u64,
}

impl Busy {
    pub(super) fn start(ui: Option<&SharedUi>, label: &str) -> Self {
        let Some(ui) = ui else {
            return Self { ui: None, id: 0 };
        };
        let mut state = lock(ui);
        let id = state.id();
        state.status = Some(Status {
            label: label.to_string(),
            id,
        });
        drop(state);
        Self {
            ui: Some(Arc::clone(ui)),
            id,
        }
    }

    pub(super) fn stop(&mut self) {
        if let Some(ui) = self.ui.take() {
            let mut state = lock(&ui);
            if state
                .status
                .as_ref()
                .is_some_and(|status| status.id == self.id)
            {
                state.status = None;
            }
        }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------ items

/// What a renderer gets to draw a transcript item.
pub(super) struct Ctx {
    pub(super) theme: Theme,
    /// Content width (the renderers' `term_width()` agrees with it).
    pub(super) width: usize,
    /// Rows available to the transcript — the home mix sizes itself to it.
    pub(super) height: usize,
    /// The playing track, so lists mark it with ▶ as it changes.
    pub(super) current: Option<u64>,
    /// Animation frame (0 when shimmer is off).
    pub(super) tick: u64,
    pub(super) account_gen: u64,
}

#[derive(Clone, Copy, PartialEq)]
struct Key {
    width: usize,
    height: usize,
    theme: Theme,
    current: Option<u64>,
    tick: u64,
    account: u64,
}

type Render = Box<dyn Fn(&Ctx) -> String + Send>;
type Resolver = Arc<dyn Fn(u32) -> Option<Action> + Send + Sync>;

enum Body {
    Lines(Vec<String>),
    Dynamic { render: Render, animated: bool },
}

/// One block of transcript output: static lines, or a renderer that redraws
/// on resize, theme change and track change. `resolve` maps the hit ids its
/// text carries to actions.
pub(super) struct Item {
    body: Body,
    resolve: Option<Resolver>,
    cache: Option<(Key, Vec<String>)>,
}

impl Item {
    /// Static text (a trailing newline is dropped; inner ones split rows).
    pub(super) fn text(text: &str) -> Self {
        let body = text.strip_suffix('\n').unwrap_or(text);
        Self {
            body: Body::Lines(body.split('\n').map(str::to_string).collect()),
            resolve: None,
            cache: None,
        }
    }

    /// One clickable line.
    pub(super) fn clickable(line: &str, action: Action) -> Self {
        let body = line.strip_suffix('\n').unwrap_or(line);
        Self::text(&hit(0, body)).on_click(move |id| (id == 0).then(|| action.clone()))
    }

    /// A block re-rendered from state whenever the width, theme or playing
    /// track changes.
    pub(super) fn dynamic(render: impl Fn(&Ctx) -> String + Send + 'static) -> Self {
        Self {
            body: Body::Dynamic {
                render: Box::new(render),
                animated: false,
            },
            resolve: None,
            cache: None,
        }
    }

    pub(super) fn on_click(
        mut self,
        resolve: impl Fn(u32) -> Option<Action> + Send + Sync + 'static,
    ) -> Self {
        self.resolve = Some(Arc::new(resolve));
        self
    }

    fn refresh(&mut self, ctx: &Ctx) {
        let Body::Dynamic { render, animated } = &self.body else {
            return;
        };
        let key = Key {
            width: ctx.width,
            height: ctx.height,
            theme: ctx.theme,
            current: ctx.current,
            tick: if *animated { ctx.tick } else { 0 },
            account: ctx.account_gen,
        };
        if self
            .cache
            .as_ref()
            .is_some_and(|(cached, _)| *cached == key)
        {
            return;
        }
        let text = render(ctx);
        let body = text.strip_suffix('\n').unwrap_or(&text);
        let lines = if body.is_empty() {
            Vec::new()
        } else {
            body.split('\n').map(str::to_string).collect()
        };
        self.cache = Some((key, lines));
    }

    fn lines(&self) -> &[String] {
        match &self.body {
            Body::Lines(lines) => lines,
            Body::Dynamic { .. } => self
                .cache
                .as_ref()
                .map(|(_, lines)| lines.as_slice())
                .unwrap_or(&[]),
        }
    }
}

/// A list a track row came from — what a click on that row plays.
pub(super) struct TrackList {
    pub(super) title: String,
    pub(super) entries: Vec<Entry>,
}

/// What clicking a transcript region does.
#[derive(Clone)]
pub(super) enum Action {
    /// Play `list.entries[index]`, queueing the playable rest of the list.
    Play { list: Arc<TrackList>, index: usize },
    /// Load a playlist / album as the current list.
    OpenPlaylist { id: u64, title: String },
    /// Open a user's profile page.
    Profile(String),
    /// Run a command line.
    Run(String),
    /// Put text into the prompt (help rows).
    Insert(String),
}

/// Work for the shell, run one at a time.
pub(super) enum Job {
    /// Something typed at the prompt: echoed, routed, dispatched.
    Line(String),
    /// A tab-bar destination (home, trending, explore, likes, help) opened
    /// directly without an echoed prompt line.
    ViewTab(String),
    /// An internal command (startup `home`), dispatched without an echo.
    Command(String),
    Action(Action),
    Enqueue(Box<Track>),
    PlayTracks {
        tracks: Vec<Track>,
        start: usize,
    },
}

// ------------------------------------------------------------------ pages

struct PageSlot {
    id: u64,
    content: String,
    tx: mpsc::UnboundedSender<PageEvent>,
}

/// Input for an open page.
pub(super) enum PageEvent {
    Key(KeyEvent),
    /// A click on hit `id`; `frac` is where in the region it landed (0..1),
    /// for seek bars.
    Click {
        id: u32,
        frac: f32,
        right: bool,
    },
    /// Wheel notches: negative is up.
    Wheel(i32),
}

/// A full-screen page (settings, queue, profile…) while it is open. It
/// replaces the prompt; the transcript stays visible above it and the
/// player bar below. Dropping it closes the page.
pub(super) struct Page {
    ui: SharedUi,
    id: u64,
    rx: mpsc::UnboundedReceiver<PageEvent>,
}

impl Page {
    pub(super) fn open(ui: &SharedUi) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = lock(ui);
        let id = state.id();
        // A page covers the view without replacing it: closing the page
        // shows the view again.
        state.menu.text.clear();
        state.menu.items.clear();
        state.menu.kind = MenuKind::None;
        state.page = Some(PageSlot {
            id,
            content: String::new(),
            tx,
        });
        state.hover = None;
        drop(state);
        Self {
            ui: Arc::clone(ui),
            id,
            rx,
        }
    }

    /// Replace what the page shows.
    pub(super) fn show(&self, content: String) {
        let mut state = lock(&self.ui);
        if let Some(slot) = state.page.as_mut()
            && slot.id == self.id
        {
            slot.content = content;
        }
    }

    /// The next event, or `None` after one animation frame without input.
    pub(super) async fn next(&mut self) -> Option<PageEvent> {
        match tokio::time::timeout(Duration::from_millis(80), self.rx.recv()).await {
            Ok(Some(event)) => Some(event),
            // Sender gone (the slot was replaced): behave like a quiet frame
            // instead of spinning.
            Ok(None) => {
                tokio::time::sleep(Duration::from_millis(80)).await;
                None
            }
            Err(_) => None,
        }
    }

    /// [`Page::next`] for list pages, mouse folded into keys: a click selects
    /// row `id` and presses Enter (right-click presses Delete), the wheel
    /// presses ↑/↓.
    pub(super) async fn next_key(&mut self, selected: &mut usize) -> Option<KeyEvent> {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match self.next().await? {
            PageEvent::Key(event) => Some(event),
            PageEvent::Click { id, right, .. } => {
                *selected = id as usize;
                Some(key(if right {
                    KeyCode::Delete
                } else {
                    KeyCode::Enter
                }))
            }
            PageEvent::Wheel(delta) => Some(key(if delta < 0 {
                KeyCode::Up
            } else {
                KeyCode::Down
            })),
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        let mut state = lock(&self.ui);
        if state.page.as_ref().is_some_and(|slot| slot.id == self.id) {
            state.page = None;
            state.page_rows = None;
        }
    }
}

// --------------------------------------------------------------- commands

/// How a command word typed *without* a slash is recognised; anything else
/// is a search, so song titles like "home sweet home" still search.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Bare {
    /// Only on its own: `queue`, `next`.
    Exact,
    /// With any arguments: `play …`, `seek …`.
    Args,
    /// On its own or with an `@user`: `likes`, `likes @someone`.
    At,
}

/// One entry of the `/` menu.
#[derive(Debug, PartialEq)]
pub(super) struct CommandSpec {
    pub(super) name: &'static str,
    pub(super) aliases: &'static [&'static str],
    /// Argument hint: `<x>` is required, `[x]` optional, empty for none.
    pub(super) usage: &'static str,
    pub(super) desc: &'static str,
    pub(super) bare: Bare,
}

impl CommandSpec {
    pub(super) fn requires_arg(&self) -> bool {
        self.usage.starts_with('<')
    }
}

macro_rules! cmd {
    ($name:literal, [$($alias:literal),*], $usage:literal, $desc:literal, $bare:ident) => {
        CommandSpec {
            name: $name,
            aliases: &[$($alias),*],
            usage: $usage,
            desc: $desc,
            bare: Bare::$bare,
        }
    };
}

/// Every command the shell dispatches, in menu order (most used first).
pub(super) const COMMANDS: &[CommandSpec] = &[
    cmd!(
        "play",
        ["p"],
        "<song|n|url>",
        "play a song (starts a radio), a row or a link",
        Args
    ),
    cmd!("search", ["s"], "<query>", "find tracks", Args),
    cmd!(
        "home",
        [],
        "",
        "your mix: likes, recently played, trending",
        Exact
    ),
    cmd!(
        "likes",
        ["l"],
        "[@user]",
        "your liked tracks, or someone else's",
        At
    ),
    cmd!(
        "trending",
        ["fresh", "charts"],
        "",
        "what's hot on SoundCloud",
        Exact
    ),
    cmd!(
        "explore",
        ["browse", "discover"],
        "",
        "editorial rows, curated playlists, genres",
        Exact
    ),
    cmd!(
        "stream",
        ["feed"],
        "",
        "new tracks from people you follow",
        Exact
    ),
    cmd!(
        "queue",
        [],
        "",
        "the play queue — click plays, right-click removes",
        Exact
    ),
    cmd!(
        "history",
        ["recent", "recentlyplayed", "recently"],
        "[clear]",
        "recently played",
        Exact
    ),
    cmd!("playlists", ["pl"], "", "your playlists", Exact),
    cmd!("pause", [], "", "pause playback", Exact),
    cmd!("resume", ["r"], "", "continue playback", Exact),
    cmd!("toggle", [], "", "play / pause", Exact),
    cmd!("next", ["n", "skip"], "", "next track", Exact),
    cmd!(
        "prev",
        ["previous", "back"],
        "",
        "previous track (or restart this one)",
        Exact
    ),
    cmd!("shuffle", [], "[on|off]", "toggle random order", Args),
    cmd!("repeat", [], "[off|all|one]", "cycle the repeat mode", Args),
    cmd!(
        "seek",
        [],
        "<±s|m:ss>",
        "jump within the track — seek +10, seek 1:12",
        Args
    ),
    cmd!(
        "vol",
        ["volume"],
        "<0-130|±n>",
        "set the volume — vol 60, vol +5",
        Args
    ),
    cmd!(
        "playnext",
        ["pn"],
        "<words|url>",
        "play a track right after this one",
        Args
    ),
    cmd!(
        "enqueue",
        ["eq"],
        "<words|url>",
        "add a track to the end of the queue",
        Args
    ),
    cmd!("now", ["np", "status"], "", "what's playing", Exact),
    cmd!(
        "live",
        ["viz", "playing"],
        "",
        "animated now-playing view",
        Exact
    ),
    cmd!(
        "cover",
        ["art"],
        "",
        "album art of the current track",
        Exact
    ),
    cmd!(
        "info",
        ["track"],
        "[n]",
        "genre, plays, likes, date, description",
        Exact
    ),
    cmd!("comments", [], "", "comments on the current track", Exact),
    cmd!("likers", [], "", "who liked the current track", Exact),
    cmd!("reposters", [], "", "who reposted the current track", Exact),
    cmd!(
        "appears",
        ["appearsin"],
        "",
        "playlists that contain the current track",
        Exact
    ),
    cmd!(
        "alt",
        ["a"],
        "",
        "alternate uploads of the current track",
        Exact
    ),
    cmd!(
        "force",
        ["f"],
        "<n|words>",
        "force-try a ⊘ marked track",
        Args
    ),
    cmd!(
        "web",
        ["o"],
        "",
        "open the current track in your browser",
        Exact
    ),
    cmd!(
        "like",
        ["unlike"],
        "",
        "like it on soundcloud.com (opens the browser)",
        Exact
    ),
    cmd!(
        "find",
        [],
        "<kind> <query>",
        "tracks, albums, playlists, users or all",
        Args
    ),
    cmd!(
        "suggest",
        [],
        "<query>",
        "SoundCloud's search autocomplete",
        Args
    ),
    cmd!("genres", [], "", "trending-by-genre rows", Exact),
    cmd!(
        "genre",
        [],
        "<n|name>",
        "play a genre row — genre trap",
        Args
    ),
    cmd!(
        "mix",
        ["station", "stations"],
        "[n|name]",
        "Your Mix, Daily Drops, artist stations",
        Args
    ),
    cmd!(
        "open",
        [],
        "<n>",
        "open playlist n from the last list",
        Args
    ),
    cmd!(
        "more",
        ["nextpage"],
        "",
        "load the next page of the current list",
        Exact
    ),
    cmd!(
        "profile",
        ["whois"],
        "[@user]",
        "a profile: tracks, playlists, likes, history",
        At
    ),
    cmd!("followers", [], "[@user]", "who follows a user", At),
    cmd!(
        "following",
        ["followings"],
        "[@user]",
        "who a user follows",
        At
    ),
    cmd!("tracks", [], "[@user]", "a user's uploads", At),
    cmd!("top", [], "[@user]", "a user's most played tracks", At),
    cmd!("albums", [], "[@user]", "a user's albums", At),
    cmd!(
        "spotlight",
        ["pinned"],
        "[@user]",
        "a user's pinned tracks",
        At
    ),
    cmd!(
        "restore",
        ["continue"],
        "",
        "resume your last session",
        Exact
    ),
    cmd!("clearhistory", [], "", "forget the play history", Exact),
    cmd!(
        "player",
        [],
        "[on|off]",
        "show or hide the player bar",
        Args
    ),
    cmd!("settings", ["setting"], "", "toggles and values", Exact),
    cmd!("themes", [], "", "pick a color theme", Exact),
    cmd!("theme", [], "[name]", "list or switch themes", Args),
    cmd!("login", [], "", "sign in through your browser", Exact),
    cmd!("logout", [], "", "sign out", Exact),
    cmd!("whoami", [], "", "the signed-in profile", Exact),
    cmd!(
        "account",
        ["tier", "plan"],
        "",
        "what's free, what signing in unlocks",
        Exact
    ),
    cmd!("clear", ["cls"], "", "clear the transcript", Exact),
    cmd!("help", ["?", "h"], "", "every command", Exact),
    cmd!("quit", ["exit", "q"], "", "leave soundcli", Exact),
];

/// The spec for a command word or alias.
pub(super) fn find_command(word: &str) -> Option<&'static CommandSpec> {
    let word = word.trim().trim_start_matches('/').to_lowercase();
    COMMANDS
        .iter()
        .find(|spec| spec.name == word || spec.aliases.contains(&word.as_str()))
}

/// Menu entries for a `/query`: name prefix matches first, then alias
/// prefixes, then substring matches — never capped, the menu scrolls.
/// Mid-word hits only count from three letters (`se` must not pull in
/// "pau·se" or "brow·ser"), and descriptions match on word starts.
fn describes(text: &str, query: &str) -> bool {
    query.chars().count() >= 3
        && text
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.to_lowercase().starts_with(query))
}

/// Commands left out of the `/` menu because another entry does the same
/// (`themes`, `history clear`). Typed, they still work.
const MENU_HIDDEN: &[&str] = &["theme", "clearhistory"];

pub(super) fn command_matches(query: &str) -> Vec<&'static CommandSpec> {
    let query = query.to_lowercase();
    let mut prefix = Vec::new();
    let mut alias = Vec::new();
    let mut contains = Vec::new();
    for spec in COMMANDS {
        if MENU_HIDDEN.contains(&spec.name) {
            continue;
        }
        if spec.name.starts_with(&query) {
            prefix.push(spec);
        } else if spec.aliases.iter().any(|a| a.starts_with(&query)) {
            alias.push(spec);
        } else if (query.chars().count() >= 3 && spec.name.contains(&query))
            || describes(spec.desc, &query)
        {
            contains.push(spec);
        }
    }
    prefix.extend(alias);
    prefix.extend(contains);
    prefix
}

/// Whether a line typed without a slash is a command (vs. a search).
pub(super) fn is_command_line(line: &str) -> bool {
    let (word, rest) = split_command(line.trim());
    let Some(spec) = find_command(word) else {
        return false;
    };
    match spec.bare {
        Bare::Exact => rest.is_empty(),
        Bare::Args => true,
        Bare::At => rest.is_empty() || rest.starts_with('@'),
    }
}

/// Turn a typed line into a dispatchable command: slash commands and `@user`
/// pass through, links play, known commands run, anything else searches.
pub(super) fn route_line(line: &str) -> String {
    let line = line.trim();
    if line.starts_with('/') || line.starts_with('@') {
        return line.to_string();
    }
    let lower = line.to_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("soundcloud.com/")
        || lower.starts_with("on.soundcloud.com/")
    {
        let url = if lower.starts_with("http") {
            line.to_string()
        } else {
            format!("https://{line}")
        };
        return format!("play {url}");
    }
    if is_command_line(line) {
        return line.to_string();
    }
    format!("search {line}")
}

// ------------------------------------------------------------------- menu

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum MenuKind {
    #[default]
    None,
    Commands,
    Tracks,
    Users,
    Hint,
}

#[derive(Clone)]
enum MenuItem {
    Command(&'static CommandSpec),
    Track { track: Box<Track>, liked: bool },
    SearchAll(String),
    User(Box<User>),
    Hint(String),
    Loading(String),
}

#[derive(Default)]
struct Menu {
    /// The input text this menu describes.
    text: String,
    kind: MenuKind,
    items: Vec<MenuItem>,
    selected: usize,
    /// Query waiting for its debounce, and when it was typed.
    pending: Option<(String, Instant)>,
    /// Remote results arrived for `text`.
    loaded: bool,
}

impl Menu {
    fn visible(&self) -> bool {
        self.kind != MenuKind::None && !self.items.is_empty()
    }

    fn selectable(&self) -> bool {
        self.visible()
            && matches!(
                self.kind,
                MenuKind::Commands | MenuKind::Tracks | MenuKind::Users
            )
    }

    fn step(&mut self, delta: i32) {
        let len = self.items.len();
        if len == 0 {
            return;
        }
        let next = (self.selected as i64 + delta as i64).rem_euclid(len as i64) as usize;
        self.selected = next;
        // Skip a loading placeholder.
        if matches!(self.items[self.selected], MenuItem::Loading(_)) && len > 1 {
            self.step(delta.signum());
        }
    }
}

/// What the prompt text currently asks for.
#[derive(Debug, PartialEq)]
enum Intent {
    Empty,
    CommandPrefix(String),
    CommandArgs(&'static CommandSpec),
    UnknownSlash,
    User(String),
    Url,
    Command(&'static CommandSpec),
    Search(String),
}

fn intent(text: &str) -> Intent {
    let trimmed = text.trim_start();
    if trimmed.trim().is_empty() {
        return Intent::Empty;
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        if !rest.contains(char::is_whitespace) {
            return Intent::CommandPrefix(rest.to_string());
        }
        let (word, _) = split_command(rest);
        return match find_command(word) {
            Some(spec) => Intent::CommandArgs(spec),
            None => Intent::UnknownSlash,
        };
    }
    if let Some(rest) = trimmed.strip_prefix('@') {
        if !rest.contains(char::is_whitespace) {
            return Intent::User(rest.to_string());
        }
        return Intent::Command(find_command("profile").expect("profile is a command"));
    }
    let routed = route_line(trimmed);
    if routed.starts_with("play http") && !is_command_line(trimmed) {
        return Intent::Url;
    }
    if let Some(query) = routed.strip_prefix("search ")
        && !is_command_line(trimmed)
    {
        return Intent::Search(query.trim().to_string());
    }
    let (word, _) = split_command(trimmed);
    match find_command(word) {
        Some(spec) => Intent::Command(spec),
        None => Intent::Search(trimmed.trim().to_string()),
    }
}

enum Suggestion {
    Tracks(String, Vec<Track>),
    Users(String, Vec<User>),
}

// --------------------------------------------------------------- hit map

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    TabBar(usize),
    Item { item: usize, id: u32 },
    Page(u32),
    Menu(usize),
    Player(u32),
    JumpBottom,
    Prompt,
}

#[derive(Clone, Copy, Debug)]
struct Region {
    row: u16,
    start: u16,
    end: u16,
    target: Target,
    kind: SpanKind,
}

const P_PREV: u32 = 1;
const P_TOGGLE: u32 = 2;
const P_NEXT: u32 = 3;
const P_SEEK: u32 = 4;
const P_SHUFFLE: u32 = 5;
const P_REPEAT: u32 = 6;
const P_VOL_DOWN: u32 = 7;
const P_VOL_UP: u32 = 8;
const P_TITLE: u32 = 9;
const P_VOLUME: u32 = 10;
const P_RESTORE: u32 = 11;
/// Hit ids on the pinned tab bar: `TAB_BAR_HIT_BASE + chip index`.
const TAB_BAR_HIT_BASE: u32 = 700_000_000;

/// How a composed row maps its spans to targets.
#[derive(Clone, Copy)]
enum RowKind {
    Plain,
    TabBar,
    Item(usize),
    Page,
    Menu(usize),
    Player,
    Prompt,
    Jump,
}

struct RawRow {
    text: String,
    width: usize,
    suffix: String,
    kind: RowKind,
}

impl RawRow {
    fn new(text: impl Into<String>, width: usize, kind: RowKind) -> Self {
        Self {
            text: text.into(),
            width,
            suffix: String::new(),
            kind,
        }
    }
}

// ------------------------------------------------------------- renderers

/// The spinner glyphs above the prompt, swept back and forth.
const SPIN: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✽"];

fn spin_glyph(tick: u64) -> &'static str {
    let period = (SPIN.len() * 2 - 2) as u64;
    let phase = (tick / 2) % period;
    let index = if phase < SPIN.len() as u64 {
        phase
    } else {
        period - phase
    };
    SPIN[index as usize]
}

const WELCOME_CHIPS: [(&str, &str); 6] = [
    ("✻", "home"),
    ("✶", "trending"),
    ("✧", "explore"),
    ("✷", "likes"),
    ("◉", "profile"),
    ("?", "help"),
];

/// The pinned tab bar at the very top of the screen (one row): the main
/// destinations, with the open tab highlighted. Clicks map via `on_click`
/// to `Action::Run(name)` without echoing into the view below.
fn tab_bar_line(theme: &Theme, width: usize, active: &str, user: Option<&str>) -> String {
    let active = match active {
        "l" => "likes",
        "?" | "h" => "help",
        "fresh" | "charts" => "trending",
        other => other,
    };
    // Full labels when they fit; narrower terminals drop the glyphs, then
    // the slashes, then the padding, and at last show glyphs only, so the
    // bar never wraps.
    #[derive(Clone, Copy)]
    enum Form {
        Full,
        Slash,
        Name,
        Tight,
        Glyph,
    }
    let chips_for = |form: Form| {
        let mut chips = String::from(match form {
            Form::Tight | Form::Glyph => " ",
            _ => "  ",
        });
        for (index, (glyph, name)) in WELCOME_CHIPS.iter().enumerate() {
            if index > 0 {
                chips.push(' ');
            }
            let on = *name == active;
            let label = match form {
                Form::Full => format!(" {glyph} /{name} "),
                Form::Slash => format!(" /{name} "),
                Form::Name => format!(" {name} "),
                Form::Tight => (*name).to_string(),
                Form::Glyph => (*glyph).to_string(),
            };
            let painted = if on {
                theme.accent_bold(&label)
            } else {
                theme.muted(&label)
            };
            chips.push_str(&hit(TAB_BAR_HIT_BASE + index as u32, &painted));
        }
        chips
    };
    let status = match user {
        Some(name) => theme.dim(&truncate(&format!("  @{name}"), 18)),
        None => String::new(),
    };
    // The widest form that still leaves room for the @handle; when nothing
    // does, the handle goes first.
    let forms = [
        Form::Full,
        Form::Slash,
        Form::Name,
        Form::Tight,
        Form::Glyph,
    ];
    let fits = |chips: &String, status: &str| {
        tui::visible_width(chips) + tui::visible_width(status) <= width
    };
    let (chips, status) = forms
        .iter()
        .map(|&form| chips_for(form))
        .find(|chips| fits(chips, &status))
        .map(|chips| (chips, status.clone()))
        .or_else(|| {
            forms
                .iter()
                .map(|&form| chips_for(form))
                .find(|chips| fits(chips, ""))
                .map(|chips| (chips, String::new()))
        })
        .unwrap_or_else(|| (chips_for(Form::Glyph), String::new()));
    let used = tui::visible_width(&chips) + tui::visible_width(&status);
    let pad = width.saturating_sub(used);
    format!("{chips}{}{status}", " ".repeat(pad))
}

/// The prompt box: rounded border, accent `›`, the text with an inverse
/// cursor cell (or a dim placeholder). Returns the three rows and the
/// column where the text starts (for click-to-place).
fn prompt_lines(
    theme: &Theme,
    input: &ChatInput,
    width: usize,
    busy: bool,
) -> ([String; 3], usize) {
    let inner = width.saturating_sub(2);
    let border = |left: &str, right: &str| {
        format!(
            "{}{}{}",
            theme.dim(left),
            theme.dim(&"─".repeat(inner)),
            theme.dim(right)
        )
    };
    let top = border("╭", "╮");
    let bottom = border("╰", "╯");
    // "│ › " + text + "│"
    let text_col = 4usize;
    let avail = width.saturating_sub(text_col + 2).max(1);
    let cursor = |s: &str| {
        if theme.enabled {
            format!("\x1b[7m{s}\x1b[27m")
        } else {
            format!("[{s}]")
        }
    };
    let body = if input.text.is_empty() {
        let hint = if busy {
            "type to queue the next command…"
        } else {
            "type a song or / for commands"
        };
        let hint = truncate(hint, avail.saturating_sub(1));
        format!("{}{}", cursor(" "), theme.dim(&hint))
    } else {
        let (before, after) = input.text.split_at(input.cursor);
        let mut after_chars = after.chars();
        let under = after_chars.next();
        let rest: String = after_chars.collect();
        let under_s = under.map(String::from).unwrap_or_else(|| " ".into());
        // Keep the cursor visible: trim the head of long input.
        let before_budget = avail.saturating_sub(display_width(&under_s) + 1);
        let before = if display_width(before) > before_budget {
            tail_fit(before, before_budget)
        } else {
            before.to_string()
        };
        let rest_budget = avail.saturating_sub(display_width(&before) + display_width(&under_s));
        let rest = truncate(&rest, rest_budget);
        format!("{before}{}{rest}", cursor(&under_s))
    };
    let line = format!("{} {} {}", theme.dim("│"), theme.accent("›"), body);
    // Pad to the right border: layout() fits rows, but the border must sit
    // in the last column.
    let used = tui::visible_width(&line);
    let pad = width.saturating_sub(used + 1);
    let line = format!("{line}{}{}", " ".repeat(pad), theme.dim("│"));
    ([top, line, bottom], text_col)
}

/// The bottom player line with clickable controls. Exactly `width` columns
/// once laid out.
fn player_line(
    theme: &Theme,
    snapshot: &PlayerSnapshot,
    width: usize,
    tick: u64,
    shimmer: bool,
    can_restore: bool,
) -> String {
    let Some(track) = &snapshot.now_playing else {
        let mut line = format!(" {} ", theme.dim("▪"));
        if let Some(status) = engine_problem(snapshot) {
            line.push_str(&theme.error(&truncate(status, width.saturating_sub(4))));
            return line;
        }
        line.push_str(&theme.dim("nothing playing"));
        if can_restore {
            line.push_str(&theme.dim("  ·  "));
            line.push_str(&button(P_RESTORE, &theme.accent("↻ resume last session")));
        }
        return line;
    };
    let paused = snapshot.paused;
    let loading = !paused && starting(snapshot);
    let state = if loading {
        spin_glyph(tick).to_string()
    } else if paused {
        "⏸".to_string()
    } else {
        "▶".to_string()
    };
    let known = snapshot.duration > 0.0;
    let time = if known {
        position_label(snapshot.position, snapshot.duration)
    } else {
        "--:-- / --:--".into()
    };
    let wide = width >= 72;
    let show_bar = width >= 52;
    let controls_plain = "⏮  ⏯  ⏭";
    let modes_w = if wide { 2 + 3 } else { 0 };
    let vol_text = format!("{:.0}%", snapshot.volume);
    let vol_w = if wide { 2 + 2 + vol_text.len() + 2 } else { 0 };
    let bar_w = if show_bar {
        (width / 4).clamp(10, 32)
    } else {
        0
    };
    let fixed = 3
        + 3
        + display_width(controls_plain)
        + 2
        + if show_bar { bar_w + 1 } else { 0 }
        + display_width(&time)
        + modes_w
        + vol_w
        + 1;
    let title_w = width.saturating_sub(fixed).max(6);
    let title = pad(
        &truncate(&format!("{} — {}", track.title, track.artist()), title_w),
        title_w,
    );
    let ratio = if known {
        (snapshot.position / snapshot.duration).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut out = format!(" {} ", theme.accent(&state));
    out.push_str(&button(P_TITLE, &theme.bold(&title)));
    out.push_str("   ");
    out.push_str(&button(P_PREV, &theme.muted("⏮")));
    out.push_str("  ");
    out.push_str(&button(
        P_TOGGLE,
        // The button shows what clicking it does: ▶ to resume while paused,
        // ⏸ to pause while playing (and a spinner while starting).
        &theme.accent_bold(if loading {
            spin_glyph(tick)
        } else if paused {
            "▶"
        } else {
            "⏸"
        }),
    ));
    out.push_str("  ");
    out.push_str(&button(P_NEXT, &theme.muted("⏭")));
    out.push_str("  ");
    if show_bar {
        out.push_str(&bar(
            P_SEEK,
            &progress_bar(theme, ratio, bar_w, shimmer.then_some(tick)),
        ));
        out.push(' ');
    }
    out.push_str(&theme.dim(&time));
    if wide {
        out.push_str("  ");
        let shuffle = if snapshot.shuffle {
            theme.accent("⇄")
        } else {
            theme.dim("⇄")
        };
        out.push_str(&button(P_SHUFFLE, &shuffle));
        out.push(' ');
        let repeat = match snapshot.repeat {
            RepeatMode::Off => theme.dim("↻"),
            RepeatMode::All => theme.accent("↻"),
            RepeatMode::One => theme.accent("↺"),
        };
        out.push_str(&button(P_REPEAT, &repeat));
        out.push_str("  ");
        out.push_str(&button(P_VOL_DOWN, &theme.dim("−")));
        out.push(' ');
        out.push_str(&button(P_VOLUME, &theme.muted(&vol_text)));
        out.push(' ');
        out.push_str(&button(P_VOL_UP, &theme.dim("+")));
    }
    out
}

fn menu_row(theme: &Theme, item: &MenuItem, selected: bool, width: usize) -> String {
    let marker = if selected {
        theme.accent("›")
    } else {
        " ".to_string()
    };
    let paint = |text: &str| {
        if selected {
            theme.accent_bold(text)
        } else {
            text.to_string()
        }
    };
    match item {
        MenuItem::Command(spec) => {
            let head = if spec.usage.is_empty() {
                format!("/{}", spec.name)
            } else {
                format!("/{} {}", spec.name, spec.usage)
            };
            let head_w = 26.min(width / 2);
            let head = pad(&truncate(&head, head_w), head_w);
            let desc = truncate(spec.desc, width.saturating_sub(head_w + 5));
            format!(" {marker} {}  {}", paint(&head), theme.dim(&desc))
        }
        MenuItem::Track { track, liked } => {
            let dur = track.duration_label();
            let tag = if *liked { "♥ " } else { "  " };
            let text_w = width.saturating_sub(6 + display_width(&dur) + 2).max(8);
            let text = pad(
                &truncate(&format!("{} — {}", track.title, track.artist()), text_w),
                text_w,
            );
            format!(
                " {marker} {}{}  {}",
                theme.accent(tag),
                paint(&text),
                theme.dim(&dur)
            )
        }
        MenuItem::SearchAll(query) => {
            let text = truncate(
                &format!("⌕ search SoundCloud for “{query}”"),
                width.saturating_sub(5),
            );
            format!(
                " {marker} {}",
                if selected {
                    paint(&text)
                } else {
                    theme.muted(&text)
                }
            )
        }
        MenuItem::User(user) => {
            // Display names are not unique (“A”); the @handle from the
            // profile link is, so show both.
            let name = super::display_name(user);
            let handle = format!("@{}", super::user_handle(user));
            let mut meta = handle.clone();
            if let Some(n) = user.followers_count {
                let noun = if n == 1 { "follower" } else { "followers" };
                meta.push_str(&format!(" · {} {noun}", fmt_count(n)));
            }
            let name_w = width.saturating_sub(display_width(&meta) + 6).max(8);
            let name = pad(&truncate(&name, name_w), name_w);
            format!(" {marker} {}  {}", paint(&name), theme.dim(&meta))
        }
        MenuItem::Hint(text) => {
            format!("   {}", theme.dim(&truncate(text, width.saturating_sub(4))))
        }
        MenuItem::Loading(text) => {
            format!("   {}", theme.dim(&truncate(text, width.saturating_sub(4))))
        }
    }
}

const SHORTCUTS: [[&str; 2]; 6] = [
    [
        "/ commands · @ people · type a song",
        "space  play / pause (empty prompt)",
    ],
    [
        "⏎ search · ↓/↑ pick a track",
        "ctrl+n / ctrl+p  next / previous",
    ],
    [
        "esc  close menu · clear · interrupt",
        "pgup / pgdn · wheel  scroll",
    ],
    [
        "click  play / open · right-click  queue",
        "home / end  oldest / newest",
    ],
    [
        "shift+drag (⌥ in iTerm2)  select text",
        "ctrl+l  clear transcript",
    ],
    [
        "ctrl+c twice / ctrl+d  quit",
        "/settings  mouse, player bar, shimmer",
    ],
];

// -------------------------------------------------------------------- app

/// Shared handles the loop needs without borrowing the shell.
pub(super) struct Env {
    pub(super) theme: SharedTheme,
    pub(super) playback: PlaybackHandle,
    pub(super) client: Client,
    pub(super) likes: Arc<Mutex<Vec<Track>>>,
    pub(super) suggestions: Arc<AtomicBool>,
    pub(super) shimmer: Arc<AtomicBool>,
    pub(super) player_bar: Arc<AtomicBool>,
    pub(super) mouse: Arc<AtomicBool>,
}

/// What an input event asks of the loop.
enum Outcome {
    None,
    Job(Job),
    Cancel,
    Quit,
}

/// The terminal side of the interactive shell.
pub(super) struct App {
    ui: SharedUi,
    screen: Screen,
    events: mpsc::UnboundedReceiver<Event>,
    env: Env,
    sugg_tx: mpsc::UnboundedSender<Suggestion>,
    sugg_rx: mpsc::UnboundedReceiver<Suggestion>,
    started: Instant,
    tick: u64,
    can_restore: bool,
    seen_skips: Vec<crate::playback::SkipNote>,
    _hits: tui::HitScope,
}

impl App {
    pub(super) fn new(ui: SharedUi, env: Env) -> io::Result<Self> {
        let hits = tui::HitScope::enable();
        let screen = Screen::enter(env.mouse.load(Ordering::Relaxed))?;
        let events = tui::spawn_events();
        let (sugg_tx, sugg_rx) = mpsc::unbounded_channel();
        let can_restore = crate::session::load().is_some_and(|s| !s.queue.is_empty());
        Ok(Self {
            ui,
            screen,
            events,
            env,
            sugg_tx,
            sugg_rx,
            started: Instant::now(),
            tick: 0,
            can_restore,
            seen_skips: Vec::new(),
            _hits: hits,
        })
    }

    /// Give the terminal back.
    pub(super) fn leave(&mut self) {
        self.screen.leave();
    }

    /// Wait for the next job: queued work first, then whatever the user does
    /// at the prompt. `None` means quit.
    pub(super) async fn next_job(&mut self) -> Option<Job> {
        loop {
            if let Some(job) = lock(&self.ui).queue.pop_front() {
                return Some(job);
            }
            self.frame();
            tokio::select! {
                event = self.events.recv() => {
                    let event = event?;
                    match self.handle_batch(event, false) {
                        Outcome::Job(job) => return Some(job),
                        Outcome::Quit => return None,
                        Outcome::Cancel | Outcome::None => {}
                    }
                }
                Some(suggestion) = self.sugg_rx.recv() => self.apply_suggestion(suggestion),
                _ = tokio::time::sleep(IDLE_FRAME) => {}
            }
        }
    }

    /// Run a job's future while keeping the screen alive: frames keep
    /// drawing, the player bar stays clickable, keys go to an open page or
    /// queue up, and Esc / Ctrl-C interrupt.
    pub(super) async fn drive<F>(&mut self, job: F) -> Result<Control>
    where
        F: Future<Output = Result<Control>>,
    {
        lock(&self.ui).busy = Some(Instant::now());
        let mut job = Box::pin(job);
        let result = loop {
            self.frame();
            tokio::select! {
                biased;
                result = &mut job => break result,
                event = self.events.recv() => {
                    let Some(event) = event else { break Ok(Control::Quit) };
                    match self.handle_batch(event, true) {
                        Outcome::Cancel => {
                            push(&self.ui, Item::text(&self.theme().dim("  ⎿ interrupted")));
                            break Ok(Control::Continue);
                        }
                        Outcome::Quit => break Ok(Control::Quit),
                        Outcome::Job(next) => {
                            let mut state = lock(&self.ui);
                            state.queue.push_back(next);
                            state.toast("queued — runs when this finishes");
                        }
                        Outcome::None => {}
                    }
                }
                Some(suggestion) = self.sugg_rx.recv() => self.apply_suggestion(suggestion),
                _ = tokio::time::sleep(BUSY_FRAME) => {}
            }
        };
        // Drop the job first: an interrupted page or spinner clears itself.
        drop(job);
        {
            let mut state = lock(&self.ui);
            state.busy = None;
            state.status = None;
            state.page = None;
            state.page_rows = None;
        }
        self.frame();
        result
    }

    fn theme(&self) -> Theme {
        *self
            .env
            .theme
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Handle one event plus everything else already waiting (mouse motion
    /// arrives in floods), stopping at the first that produces work.
    fn handle_batch(&mut self, first: Event, busy: bool) -> Outcome {
        let mut event = first;
        loop {
            match self.on_event(event, busy) {
                Outcome::None => {}
                other => return other,
            }
            match self.events.try_recv() {
                Ok(next) => event = next,
                Err(_) => return Outcome::None,
            }
        }
    }

    fn on_event(&mut self, event: Event, busy: bool) -> Outcome {
        match event {
            Event::Resize(width, height) => {
                self.screen.resized(width, height);
                Outcome::None
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key, busy),
            Event::Mouse(mouse) => self.on_mouse(mouse, busy),
            Event::Paste(text) => {
                let mut state = lock(&self.ui);
                if state.page.is_none() {
                    let clean: String = text
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    state.input.insert_str(clean.trim());
                }
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    fn on_key(&mut self, key: KeyEvent, busy: bool) -> Outcome {
        // Raw mode reports a bare LF (piped scripts, some terminals' Return)
        // as Ctrl-J: it means Enter here, as the prompt is one line.
        let key = if key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL {
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        } else {
            key
        };
        let mut state = lock(&self.ui);
        if let Some(page) = &state.page {
            let _ = page.tx.send(PageEvent::Key(key));
            return Outcome::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let empty = state.input.text.is_empty();
        if !matches!(key.code, KeyCode::Char('c')) || !ctrl {
            state.quit_armed = None;
        }
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if busy {
                    return Outcome::Cancel;
                }
                if !empty {
                    state.input.clear();
                    return Outcome::None;
                }
                if state
                    .quit_armed
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                {
                    return Outcome::Quit;
                }
                state.quit_armed = Some(Instant::now());
                Outcome::None
            }
            KeyCode::Char('d') if ctrl && empty => {
                if busy {
                    Outcome::None
                } else {
                    Outcome::Quit
                }
            }
            KeyCode::Char('l') if ctrl => {
                state.items.clear();
                state.pinned = None;
                state.top_next = false;
                state.view_restore = None;
                Outcome::None
            }
            KeyCode::Char('n') if ctrl && empty => {
                self.env.playback.send(PlaybackCmd::Next);
                state.toast("⏭ next");
                Outcome::None
            }
            KeyCode::Char('p') if ctrl && empty => {
                self.env.playback.send(PlaybackCmd::Previous);
                state.toast("⏮ previous");
                Outcome::None
            }
            // One press does one thing, most transient first: close the
            // shortcuts card, interrupt the running command (the hint says
            // so; typed text survives), clear the prompt (its menu goes with
            // it), return to the latest output.
            KeyCode::Esc => {
                if state.shortcuts {
                    state.shortcuts = false;
                } else if busy {
                    return Outcome::Cancel;
                } else if !empty {
                    state.input.clear();
                    state.hist_idx = None;
                } else if state.pinned == Some(0) || state.pinned.is_some_and(|line| line > 0) {
                    state.pinned = None;
                }
                Outcome::None
            }
            KeyCode::PageUp => {
                let page = state.transcript_rows.saturating_sub(2).max(1) as usize;
                scroll(&mut state, -(page as i64));
                Outcome::None
            }
            KeyCode::PageDown => {
                let page = state.transcript_rows.saturating_sub(2).max(1) as usize;
                scroll(&mut state, page as i64);
                Outcome::None
            }
            KeyCode::Home if empty => {
                state.pinned = Some(0);
                Outcome::None
            }
            KeyCode::End if empty => {
                state.pinned = None;
                Outcome::None
            }
            KeyCode::Up | KeyCode::Down => {
                let up = key.code == KeyCode::Up;
                // Recalled history may look like a `/command`; keep walking
                // history until the user edits the line.
                if state.hist_idx.is_none() && state.menu.selectable() {
                    state.menu.step(if up { -1 } else { 1 });
                } else {
                    history_step(&mut state, up);
                }
                Outcome::None
            }
            KeyCode::Tab => {
                complete(&mut state);
                Outcome::None
            }
            KeyCode::Enter => match submit(&mut state) {
                Some(job) => Outcome::Job(job),
                None => Outcome::None,
            },
            KeyCode::Char(' ') if empty && !ctrl => {
                let snapshot = self.env.playback.snapshot();
                if snapshot.now_playing.is_some() {
                    self.env.playback.send(PlaybackCmd::TogglePause);
                    state.toast(if snapshot.paused {
                        "▶ playing"
                    } else {
                        "⏸ paused"
                    });
                }
                Outcome::None
            }
            KeyCode::Char('?') if empty && !ctrl => {
                state.shortcuts = !state.shortcuts;
                Outcome::None
            }
            _ => {
                state.shortcuts = false;
                state.hist_idx = None;
                let _ = chat_key(&mut state.input, key);
                Outcome::None
            }
        }
    }

    fn region_at(&self, state: &UiState, col: u16, row: u16) -> Option<Region> {
        state
            .hits
            .iter()
            .find(|region| region.row == row && col >= region.start && col < region.end)
            .copied()
    }

    fn on_mouse(&mut self, mouse: crossterm::event::MouseEvent, busy: bool) -> Outcome {
        let (col, row) = (mouse.column, mouse.row);
        let mut state = lock(&self.ui);
        let region = self.region_at(&state, col, row);
        let in_page = state
            .page_rows
            .is_some_and(|(top, bottom)| row >= top && row < bottom);
        match mouse.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(_) => {
                state.hover = Some((col, row));
                if let Some(Region {
                    target: Target::Menu(index),
                    ..
                }) = region
                {
                    state.menu.selected = index;
                }
                Outcome::None
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta: i32 = if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                match region.map(|r| r.target) {
                    Some(Target::Player(P_VOLUME | P_VOL_DOWN | P_VOL_UP)) => {
                        self.env
                            .playback
                            .send(PlaybackCmd::AdjustVolume(-5.0 * delta as f64));
                    }
                    Some(Target::Player(P_SEEK)) => {
                        self.env
                            .playback
                            .send(PlaybackCmd::SeekRelative(5.0 * delta as f64));
                    }
                    Some(Target::Menu(_)) => state.menu.step(delta),
                    _ if in_page => {
                        if let Some(page) = &state.page {
                            let _ = page.tx.send(PageEvent::Wheel(delta));
                        }
                    }
                    _ => {
                        if state.menu.selectable() && row > state.transcript_rows {
                            state.menu.step(delta);
                        } else if state.page.is_some() {
                            if let Some(page) = &state.page {
                                let _ = page.tx.send(PageEvent::Wheel(delta));
                            }
                        } else {
                            scroll(&mut state, delta as i64 * WHEEL_LINES as i64);
                        }
                    }
                }
                Outcome::None
            }
            MouseEventKind::Down(button) => {
                let right = button == MouseButton::Right;
                if button == MouseButton::Middle {
                    return Outcome::None;
                }
                let Some(region) = region else {
                    // A click outside an open page closes it.
                    if state.page.is_some()
                        && !in_page
                        && row < state.transcript_rows
                        && let Some(page) = &state.page
                    {
                        let _ = page.tx.send(PageEvent::Key(KeyEvent::new(
                            KeyCode::Esc,
                            KeyModifiers::NONE,
                        )));
                    }
                    return Outcome::None;
                };
                let frac = if region.end > region.start {
                    ((col - region.start) as f32 + 0.5) / (region.end - region.start) as f32
                } else {
                    0.0
                };
                match region.target {
                    Target::TabBar(index) => {
                        if right {
                            return Outcome::None;
                        }
                        let Some((_, name)) = WELCOME_CHIPS.get(index) else {
                            return Outcome::None;
                        };
                        let name = *name;
                        // Switching tabs closes any open page first (send Esc
                        // so its loop exits cleanly), clears the old view and
                        // queues the destination tab without an echo line.
                        if let Some(page) = &state.page {
                            let _ = page.tx.send(PageEvent::Key(KeyEvent::new(
                                KeyCode::Esc,
                                KeyModifiers::NONE,
                            )));
                        }
                        // Highlight at once; the view itself is replaced when
                        // the tab's output arrives (`begin_view`).
                        state.active_tab = name.to_string();
                        state.input.clear();
                        state.menu.text.clear();
                        state.menu.items.clear();
                        state.menu.kind = MenuKind::None;
                        state.menu.selected = 0;
                        state.hover = None;
                        if busy || state.busy.is_some() {
                            state.queue.push_back(Job::ViewTab(name.to_string()));
                            return Outcome::None;
                        }
                        Outcome::Job(Job::ViewTab(name.to_string()))
                    }
                    Target::Player(id) if !right => self.player_click(&mut state, id, frac),
                    Target::Player(_) => Outcome::None,
                    Target::Page(id) => {
                        if let Some(page) = &state.page {
                            let _ = page.tx.send(PageEvent::Click { id, frac, right });
                        }
                        Outcome::None
                    }
                    Target::Menu(index) if !right => {
                        state.menu.selected = index;
                        match submit(&mut state) {
                            Some(job) => self.dispatch_or_queue(&mut state, job, busy),
                            None => Outcome::None,
                        }
                    }
                    Target::Menu(_) => Outcome::None,
                    Target::JumpBottom => {
                        state.pinned = None;
                        Outcome::None
                    }
                    Target::Prompt => {
                        place_cursor(&mut state.input, col.saturating_sub(4) as usize);
                        Outcome::None
                    }
                    Target::Item { item, id } => {
                        if state.page.is_some() {
                            let _ = state.page.as_ref().map(|page| {
                                page.tx.send(PageEvent::Key(KeyEvent::new(
                                    KeyCode::Esc,
                                    KeyModifiers::NONE,
                                )))
                            });
                            return Outcome::None;
                        }
                        let action = state
                            .items
                            .get(item)
                            .and_then(|item| item.resolve.clone())
                            .and_then(|resolve| resolve(id));
                        let Some(action) = action else {
                            return Outcome::None;
                        };
                        if right {
                            if let Action::Play { list, index } = &action
                                && let Some(entry) = list.entries.get(*index)
                            {
                                let job = Job::Enqueue(Box::new(entry.track.clone()));
                                return self.dispatch_or_queue(&mut state, job, busy);
                            }
                            return Outcome::None;
                        }
                        if let Action::Insert(text) = &action {
                            state.input.set(text.clone());
                            state.shortcuts = false;
                            return Outcome::None;
                        }
                        self.dispatch_or_queue(&mut state, Job::Action(action), busy)
                    }
                }
            }
            _ => Outcome::None,
        }
    }

    fn dispatch_or_queue(&self, state: &mut UiState, job: Job, busy: bool) -> Outcome {
        if busy || !state.queue.is_empty() {
            state.queue.push_back(job);
            state.toast("queued — runs when this finishes");
            Outcome::None
        } else {
            Outcome::Job(job)
        }
    }

    fn player_click(&self, state: &mut UiState, id: u32, frac: f32) -> Outcome {
        let playback = &self.env.playback;
        let snapshot = playback.snapshot();
        match id {
            P_PREV => playback.send(PlaybackCmd::Previous),
            P_TOGGLE => playback.send(PlaybackCmd::TogglePause),
            P_NEXT => playback.send(PlaybackCmd::Next),
            P_SEEK if snapshot.duration > 0.0 => {
                let target = (frac as f64).clamp(0.0, 1.0) * snapshot.duration;
                playback.send(PlaybackCmd::SeekAbsolute(target));
                state.toast(format!("⇥ {}", fmt_time(target)));
            }
            P_SHUFFLE => {
                playback.send(PlaybackCmd::SetShuffle(!snapshot.shuffle));
                state.toast(if snapshot.shuffle {
                    "⇄ shuffle off"
                } else {
                    "⇄ shuffle on"
                });
            }
            P_REPEAT => {
                let mode = snapshot.repeat.cycle();
                playback.send(PlaybackCmd::SetRepeat(mode));
                state.toast(format!("↻ repeat {}", mode.label()));
            }
            P_VOL_DOWN => playback.send(PlaybackCmd::AdjustVolume(-5.0)),
            P_VOL_UP => playback.send(PlaybackCmd::AdjustVolume(5.0)),
            P_TITLE => return Outcome::Job(Job::Command("live".into())),
            P_RESTORE => return Outcome::Job(Job::Line("/restore".into())),
            _ => {}
        }
        Outcome::None
    }

    // ------------------------------------------------------------ menu

    fn refresh_menu(&self, state: &mut UiState) {
        let text = state.input.text.clone();
        let suggest = self.env.suggestions.load(Ordering::Relaxed);
        if text != state.menu.text {
            state.menu.text = text.clone();
            state.menu.selected = 0;
            state.menu.loaded = false;
            state.menu.pending = None;
            let menu = &mut state.menu;
            match intent(&text) {
                Intent::Empty => {
                    menu.kind = MenuKind::None;
                    menu.items.clear();
                }
                Intent::CommandPrefix(query) => {
                    menu.kind = MenuKind::Commands;
                    menu.items = command_matches(&query)
                        .into_iter()
                        .map(MenuItem::Command)
                        .collect();
                    if menu.items.is_empty() {
                        menu.kind = MenuKind::Hint;
                        menu.items = vec![MenuItem::Hint(format!(
                            "no command “/{query}” — /help lists them all"
                        ))];
                    }
                }
                Intent::CommandArgs(spec) => {
                    menu.kind = MenuKind::Hint;
                    let usage = if spec.usage.is_empty() {
                        format!("/{} — {}", spec.name, spec.desc)
                    } else {
                        format!("/{} {} — {}", spec.name, spec.usage, spec.desc)
                    };
                    menu.items = vec![MenuItem::Hint(usage)];
                }
                Intent::UnknownSlash => {
                    menu.kind = MenuKind::Hint;
                    menu.items = vec![MenuItem::Hint(
                        "unknown command — /help lists them all".into(),
                    )];
                }
                Intent::Url => {
                    menu.kind = MenuKind::Hint;
                    menu.items = vec![MenuItem::Hint("⏎ plays this link".into())];
                }
                Intent::Command(spec) => {
                    menu.kind = MenuKind::Hint;
                    menu.items = vec![MenuItem::Hint(format!(
                        "⏎ runs /{} — {}",
                        spec.name, spec.desc
                    ))];
                }
                Intent::User(query) => {
                    if suggest {
                        menu.kind = MenuKind::Users;
                        menu.items = vec![MenuItem::Loading("… looking for people".into())];
                        menu.pending = Some((format!("@{query}"), Instant::now()));
                    } else {
                        menu.kind = MenuKind::Hint;
                        menu.items = vec![MenuItem::Hint("⏎ opens that profile".into())];
                    }
                }
                Intent::Search(query) => {
                    if suggest {
                        menu.kind = MenuKind::Tracks;
                        let likes = self
                            .env
                            .likes
                            .lock()
                            .map(|likes| {
                                likes
                                    .iter()
                                    .filter(|track| track_matches(track, &query))
                                    .take(4)
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        // "Search" first and selected: Enter always does
                        // the same thing however fast the suggestions come
                        // back; ↓ or a click picks a track instead.
                        menu.items = vec![MenuItem::SearchAll(query.clone())];
                        menu.items
                            .extend(likes.into_iter().map(|track| MenuItem::Track {
                                track: Box::new(track),
                                liked: true,
                            }));
                        menu.items.push(MenuItem::Loading(format!(
                            "… searching SoundCloud for “{query}”"
                        )));
                        menu.pending = Some((query, Instant::now()));
                    } else {
                        menu.kind = MenuKind::Hint;
                        menu.items = vec![MenuItem::Hint(format!(
                            "⏎ searches SoundCloud for “{query}”"
                        ))];
                    }
                }
            }
        }
        // Fire the debounced fetch.
        if let Some((query, at)) = state.menu.pending.clone()
            && at.elapsed() >= SUGGEST_DEBOUNCE
        {
            state.menu.pending = None;
            self.spawn_fetch(query);
        }
    }

    fn spawn_fetch(&self, query: String) {
        let client = self.env.client.clone();
        let likes = Arc::clone(&self.env.likes);
        let tx = self.sugg_tx.clone();
        tokio::spawn(async move {
            if let Some(handle) = query.strip_prefix('@') {
                let users = if handle.is_empty() {
                    // Bare `@`: the artists you listen to most.
                    let likes = likes.lock().map(|l| l.clone()).unwrap_or_default();
                    let mut seen = std::collections::HashSet::new();
                    likes
                        .iter()
                        .filter_map(|track| track.user.clone())
                        .filter(|user| seen.insert(user.username.to_lowercase()))
                        .take(MENU_ROWS)
                        .collect()
                } else {
                    client
                        .search_users(handle, MENU_ROWS as u32)
                        .await
                        .map(|results| results.collection)
                        .unwrap_or_default()
                };
                let _ = tx.send(Suggestion::Users(query, users));
                return;
            }
            // Lazily load likes once so they rank first on later queries.
            let need_likes = likes.lock().map(|l| l.is_empty()).unwrap_or(false);
            if need_likes
                && let Ok(tracks) = client.me_likes(200, 0).await
                && let Ok(mut cache) = likes.lock()
            {
                *cache = tracks;
            }
            let tracks = client
                .search_tracks(&query, 8)
                .await
                .map(|results| results.collection)
                .unwrap_or_default();
            let _ = tx.send(Suggestion::Tracks(query, tracks));
        });
    }

    fn apply_suggestion(&mut self, suggestion: Suggestion) {
        let mut state = lock(&self.ui);
        let menu = &mut state.menu;
        match suggestion {
            Suggestion::Users(query, users) => {
                let current = match intent(&menu.text) {
                    Intent::User(q) => format!("@{q}"),
                    _ => return,
                };
                if current != query {
                    return;
                }
                menu.loaded = true;
                menu.items = if users.is_empty() {
                    vec![MenuItem::Hint(
                        "nobody by that name — ⏎ tries anyway".into(),
                    )]
                } else {
                    users
                        .into_iter()
                        .map(|u| MenuItem::User(Box::new(u)))
                        .collect()
                };
                menu.selected = menu.selected.min(menu.items.len().saturating_sub(1));
            }
            Suggestion::Tracks(query, tracks) => {
                let Intent::Search(current) = intent(&menu.text) else {
                    return;
                };
                if current != query {
                    return;
                }
                menu.loaded = true;
                let mut items: Vec<MenuItem> = vec![MenuItem::SearchAll(query)];
                items.extend(
                    menu.items
                        .iter()
                        .filter(|item| matches!(item, MenuItem::Track { liked: true, .. }))
                        .cloned(),
                );
                let mut seen: std::collections::HashSet<u64> = items
                    .iter()
                    .filter_map(|item| match item {
                        MenuItem::Track { track, .. } => Some(track.id),
                        _ => None,
                    })
                    .collect();
                for entry in classify_entries(tracks) {
                    if entry.skip.is_none() && seen.insert(entry.track.id) {
                        items.push(MenuItem::Track {
                            track: Box::new(entry.track),
                            liked: false,
                        });
                    }
                    if items.len() >= MENU_ROWS {
                        break;
                    }
                }
                menu.items = items;
                menu.selected = menu.selected.min(menu.items.len().saturating_sub(1));
            }
        }
    }

    // ----------------------------------------------------------- frame

    fn frame(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        let want_mouse = self.env.mouse.load(Ordering::Relaxed);
        if want_mouse != self.screen.mouse() {
            self.screen.set_mouse(want_mouse);
        }
        let snapshot = self.env.playback.snapshot();
        self.screen.set_title(&window_title(&snapshot));
        self.note_skips(&snapshot);
        let ui = Arc::clone(&self.ui);
        let rows = {
            let mut state = lock(&ui);
            if state.page.is_none() {
                self.refresh_menu(&mut state);
            }
            self.compose(&mut state, &snapshot)
        };
        let _ = self.screen.present(&rows);
    }

    /// Surface tracks the player skipped (DRM, dead streams) in the
    /// transcript — they used to vanish silently.
    fn note_skips(&mut self, snapshot: &PlayerSnapshot) {
        if snapshot.skipped == self.seen_skips {
            return;
        }
        let theme = self.theme();
        for note in &snapshot.skipped {
            if self.seen_skips.contains(note) {
                continue;
            }
            let line = format!(
                "{} {} {}",
                theme.error("⊘"),
                theme.bold(&format!("skipped “{}”", note.title)),
                theme.dim(&format!(
                    "— {} · /alt for other uploads · /web to open it",
                    note.reason
                ))
            );
            push(&self.ui, Item::text(&line));
        }
        self.seen_skips = snapshot.skipped.clone();
    }

    fn compose(&self, state: &mut UiState, snapshot: &PlayerSnapshot) -> Vec<String> {
        let (w, h) = self.screen.size();
        let (w, h) = (w as usize, h as usize);
        let theme = self.theme();
        let shimmer = self.env.shimmer.load(Ordering::Relaxed) && theme.enabled;
        let tick = self.tick;
        if w < 24 || h < 6 {
            let mut rows = vec![tui::layout("", w, None).0; h];
            if let Some(first) = rows.first_mut() {
                *first = tui::layout(&theme.dim("window too small"), w, None).0;
            }
            state.hits.clear();
            return rows;
        }

        // ---- pinned tab bar at the top (always visible, even with a page open)
        const TAB_BAR_ROWS: usize = 1;
        let tab_line = tab_bar_line(&theme, w, &state.active_tab, state.account.as_deref());

        // ---- bottom stack, top to bottom
        let mut bottom: Vec<RawRow> = Vec::new();
        let player_on = self.env.player_bar.load(Ordering::Relaxed);
        let player_rows = usize::from(player_on);
        let mut page_top: Vec<RawRow> = Vec::new();
        let mut page_height = 0usize;
        if let Some(page) = &state.page {
            let lines: Vec<&str> = page.content.trim_end_matches('\n').split('\n').collect();
            let avail = h.saturating_sub(TAB_BAR_ROWS + player_rows + 6).max(1);
            for line in lines.iter().take(avail) {
                page_top.push(RawRow::new(*line, w, RowKind::Page));
            }
            page_height = page_top.len();
            bottom.push(RawRow::new(String::new(), w, RowKind::Plain));
            if let Some((message, at)) = &state.toast
                && at.elapsed() < TOAST_FOR
            {
                bottom.push(RawRow::new(
                    format!("  {}", theme.muted(message)),
                    w,
                    RowKind::Plain,
                ));
            }
            let (prompt, _) = prompt_lines(&theme, &state.input, w, false);
            for line in prompt {
                bottom.push(RawRow::new(line, w, RowKind::Prompt));
            }
        } else {
            // Status row: spinner while busy, else a toast, else blank.
            let status_row = if let Some(since) = state.busy {
                let label = state.status.as_ref().map(|s| s.label.clone());
                if label.is_none() && since.elapsed() < Duration::from_millis(350) {
                    String::new()
                } else {
                    let label = label.unwrap_or_else(|| "working".into());
                    let secs = since.elapsed().as_secs();
                    let queued = state.queue.len();
                    let mut meta = format!("{secs}s · esc to interrupt");
                    if queued > 0 {
                        meta.push_str(&format!(" · {queued} queued"));
                    }
                    let label = format!("{}…", capitalize(&label));
                    let painted = if shimmer {
                        theme.shimmer(&label, tick)
                    } else {
                        theme.accent(&label)
                    };
                    format!(
                        " {} {painted} {}",
                        theme.accent(spin_glyph(tick)),
                        theme.dim(&format!("({meta})"))
                    )
                }
            } else if let Some((message, at)) = &state.toast
                && at.elapsed() < TOAST_FOR
            {
                format!("  {}", theme.muted(message))
            } else {
                String::new()
            };
            bottom.push(RawRow::new(status_row, w, RowKind::Plain));

            let (prompt, _) = prompt_lines(&theme, &state.input, w, state.busy.is_some());
            bottom.push(RawRow::new(prompt[0].clone(), w, RowKind::Prompt));
            bottom.push(RawRow::new(prompt[1].clone(), w, RowKind::Prompt));
            bottom.push(RawRow::new(prompt[2].clone(), w, RowKind::Prompt));

            let max_menu = MENU_ROWS
                .min(h.saturating_sub(player_rows + 4 + 3) / 2)
                .max(1);
            if state.menu.visible() {
                let len = state.menu.items.len();
                let shown = len.min(max_menu);
                let start = if state.menu.selected >= shown {
                    state.menu.selected + 1 - shown
                } else {
                    0
                };
                let selectable = state.menu.selectable();
                for index in start..start + shown {
                    let item = &state.menu.items[index];
                    let selected = selectable && index == state.menu.selected;
                    let kind = match item {
                        MenuItem::Hint(_) | MenuItem::Loading(_) => RowKind::Plain,
                        _ => RowKind::Menu(index),
                    };
                    bottom.push(RawRow::new(menu_row(&theme, item, selected, w), w, kind));
                }
                if len > shown {
                    let more = format!(
                        "   {}",
                        theme.dim(&format!(
                            "{} of {len} · ↑/↓ for more",
                            state.menu.selected + 1
                        ))
                    );
                    if bottom.len() + player_rows + 2 < h {
                        bottom.push(RawRow::new(more, w, RowKind::Plain));
                    }
                }
            } else if state.shortcuts {
                let col = (w / 2).max(20);
                for pair in SHORTCUTS.iter().take(max_menu.max(3)) {
                    let left = pad(
                        &truncate(pair[0], col.saturating_sub(3)),
                        col.saturating_sub(2),
                    );
                    let right = truncate(pair[1], w.saturating_sub(col + 1));
                    bottom.push(RawRow::new(
                        format!("  {}{}", theme.dim(&left), theme.dim(&right)),
                        w,
                        RowKind::Plain,
                    ));
                }
            } else {
                // No standing instructions under the prompt (the spinner row
                // already says "esc to interrupt"); only the quit warning.
                if state
                    .quit_armed
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                {
                    bottom.push(RawRow::new(
                        format!("  {}", theme.accent("press ctrl-c again to quit")),
                        w,
                        RowKind::Plain,
                    ));
                }
            }
        }
        if player_on {
            let line = player_line(&theme, snapshot, w, tick, shimmer, self.can_restore);
            bottom.push(RawRow::new(line, w, RowKind::Player));
        }
        // Never let the stack eat the whole screen.
        while bottom.len() + TAB_BAR_ROWS >= h {
            let drop_at = bottom.len().saturating_sub(2);
            bottom.remove(drop_at.min(bottom.len() - 1));
        }

        // ---- middle area (transcript, or page right under the tab bar)
        let avail = h - TAB_BAR_ROWS - bottom.len();
        if page_top.len() > avail {
            page_top.truncate(avail);
            page_height = page_top.len();
        }
        let content_w = w - 1;
        state.transcript_start_row = TAB_BAR_ROWS as u16;
        WIDTH_LIMIT.store(content_w, Ordering::Relaxed);
        let ctx = Ctx {
            theme,
            width: term_width(),
            // The prompt-mode height without a menu: opening the menu or a
            // page must not re-layout (and visibly reshuffle) the home mix.
            height: h.saturating_sub(TAB_BAR_ROWS + player_rows + 4).max(1),
            current: snapshot.now_playing.as_ref().map(|track| track.id),
            tick: if shimmer {
                welcome_tick(self.started)
            } else {
                0
            },
            account_gen: state.account_gen,
        };
        for item in &mut state.items {
            item.refresh(&ctx);
        }
        let total: usize = state.items.iter().map(|item| item.lines().len()).sum();
        let max_start = total.saturating_sub(avail);
        let start = match state.pinned {
            Some(0) => 0,
            Some(line) if line < max_start => line,
            _ => {
                state.pinned = None;
                max_start
            }
        };
        let mut transcript: Vec<RawRow> = Vec::with_capacity(avail);
        let mut index = 0usize;
        'items: for (item_index, item) in state.items.iter().enumerate() {
            for line in item.lines() {
                if index >= start + avail {
                    break 'items;
                }
                if index >= start {
                    transcript.push(RawRow::new(
                        line.clone(),
                        content_w,
                        RowKind::Item(item_index),
                    ));
                }
                index += 1;
            }
        }
        while transcript.len() < avail {
            transcript.push(RawRow::new(String::new(), content_w, RowKind::Plain));
        }
        let below = total.saturating_sub(start + avail);
        if below > 0
            && let Some(last) = transcript.last_mut()
        {
            *last = RawRow::new(
                format!("  {}", theme.accent_bold(&format!("↓ {below} more lines"))),
                content_w,
                RowKind::Jump,
            );
        }
        // Scrollbar thumb in the gutter column.
        if total > avail && avail > 0 {
            let thumb = (avail * avail / total).max(1);
            let pos = (start * (avail - thumb))
                .checked_div(max_start)
                .unwrap_or(0);
            for (row, raw) in transcript.iter_mut().enumerate() {
                raw.suffix = if row >= pos && row < pos + thumb {
                    theme.dim("┃")
                } else {
                    " ".into()
                };
            }
        } else {
            for raw in &mut transcript {
                raw.suffix = " ".into();
            }
        }
        state.transcript_rows = avail as u16;
        let mut middle: Vec<RawRow> = if page_height > 0 {
            let mut rows = page_top;
            while rows.len() < avail {
                rows.push(RawRow::new(String::new(), w, RowKind::Plain));
            }
            rows
        } else {
            transcript
        };
        // Page rows occupy screen rows right below the pinned tab bar.
        state.page_rows = (page_height > 0).then(|| {
            (
                TAB_BAR_ROWS as u16,
                (TAB_BAR_ROWS + page_height.min(h - TAB_BAR_ROWS)) as u16,
            )
        });
        state.transcript_rows = avail as u16;

        // ---- lay out every row (tab bar, transcript, bottom stack), then hover
        let mut raws = Vec::with_capacity(h);
        raws.push(RawRow::new(tab_line, w, RowKind::TabBar));
        raws.append(&mut middle);
        raws.extend(bottom);
        let mut rows = Vec::with_capacity(h);
        let mut regions = Vec::new();
        for (row_index, raw) in raws.iter().enumerate() {
            let (mut text, spans) = tui::layout(&raw.text, raw.width, None);
            text.push_str(&raw.suffix);
            let row = row_index as u16;
            match raw.kind {
                RowKind::Plain => {}
                RowKind::TabBar => {
                    for span in spans {
                        let index = (span.id - TAB_BAR_HIT_BASE) as usize;
                        regions.push(Region {
                            row,
                            start: span.start,
                            end: span.end,
                            target: Target::TabBar(index),
                            kind: span.kind,
                        });
                    }
                }
                RowKind::Item(item) => {
                    for span in spans {
                        regions.push(Region {
                            row,
                            start: span.start,
                            end: span.end,
                            target: Target::Item { item, id: span.id },
                            kind: span.kind,
                        });
                    }
                }
                RowKind::Page => {
                    for span in spans {
                        regions.push(Region {
                            row,
                            start: span.start,
                            end: span.end,
                            target: Target::Page(span.id),
                            kind: span.kind,
                        });
                    }
                }
                RowKind::Player => {
                    for span in spans {
                        regions.push(Region {
                            row,
                            start: span.start,
                            end: span.end,
                            target: Target::Player(span.id),
                            kind: span.kind,
                        });
                    }
                }
                RowKind::Menu(index) => regions.push(Region {
                    row,
                    start: 0,
                    end: raw.width as u16,
                    target: Target::Menu(index),
                    kind: SpanKind::Row,
                }),
                RowKind::Prompt => regions.push(Region {
                    row,
                    start: 0,
                    end: raw.width as u16,
                    target: Target::Prompt,
                    kind: SpanKind::Row,
                }),
                RowKind::Jump => regions.push(Region {
                    row,
                    start: 0,
                    end: raw.width as u16,
                    target: Target::JumpBottom,
                    kind: SpanKind::Row,
                }),
            }
            rows.push(text);
        }
        if let Some((col, row)) = state.hover
            && let Some(region) = regions
                .iter()
                .filter(|r| r.row == row && col >= r.start && col < r.end)
                // Prefer a discrete button/bar over a containing row span.
                .min_by_key(|r| match r.kind {
                    SpanKind::Button => 0,
                    SpanKind::Bar => 1,
                    SpanKind::Row => 2,
                })
                // Menu rows already show keyboard selection in their text.
                .filter(|r| {
                    !matches!(
                        r.target,
                        Target::Prompt | Target::Menu(_) | Target::JumpBottom
                    )
                })
            && let Some(raw) = raws.get(row as usize)
        {
            let mut text = match region.kind {
                SpanKind::Bar if snapshot.duration > 0.0 => {
                    // Seek bar: a knob follows the mouse, the stretch a click
                    // would skip (or rewind) lights up, and the time label
                    // shows where the click lands: the same spot
                    // `on_mouse` seeks to.
                    let cell = col.saturating_sub(region.start) as usize;
                    let cells = region.end.saturating_sub(region.start).max(1) as usize;
                    let at = (cell as f64 + 0.5) / cells as f64 * snapshot.duration;
                    let label = fmt_time(at.min(snapshot.duration));
                    paint_bar_span(
                        &raw.text,
                        raw.width,
                        region,
                        &BarHover {
                            cell,
                            label: Some(&label),
                            colors: BarColors::new(&theme),
                        },
                    )
                }
                // Nothing to seek in (duration unknown): leave it be.
                SpanKind::Bar => tui::layout(&raw.text, raw.width, None).0,
                _ => {
                    let (on, off) = match region.kind {
                        SpanKind::Button => {
                            // Brighten the button's own glyphs (accent color,
                            // bold) with no background fill.
                            if theme.enabled {
                                let fg = theme
                                    .accent
                                    .lerp(crate::theme::Rgb::new(255, 255, 255), 0.35);
                                (
                                    format!("\x1b[1;38;2;{};{};{}m", fg.r, fg.g, fg.b),
                                    "\x1b[22;39m".to_string(),
                                )
                            } else {
                                ("\x1b[1;7m".into(), "\x1b[22;27m".into())
                            }
                        }
                        SpanKind::Row => {
                            // The row's text turns accent (bold); no
                            // background box.
                            if theme.enabled {
                                let accent = theme.accent;
                                (
                                    format!("\x1b[1;38;2;{};{};{}m", accent.r, accent.g, accent.b),
                                    "\x1b[22;39m".to_string(),
                                )
                            } else {
                                ("\x1b[1m".into(), "\x1b[22m".into())
                            }
                        }
                        SpanKind::Bar => unreachable!(),
                    };
                    // A row highlights its text only, not the panel's
                    // borders and padding around it.
                    let (start, end) = if region.kind == SpanKind::Row {
                        text_span(&raw.text, region.start, region.end)
                    } else {
                        (region.start, region.end)
                    };
                    let highlight = Highlight {
                        start,
                        end,
                        on: &on,
                        off: &off,
                    };
                    tui::layout(&raw.text, raw.width, Some(&highlight)).0
                }
            };
            text.push_str(&raw.suffix);
            rows[row as usize] = text;
        }
        state.hits = regions;
        rows
    }
}

/// Columns `[start, end)` of a row span narrowed to its text: box borders
/// (`│`) and the blanks next to them are left out of the hover color.
fn text_span(text: &str, start: u16, end: u16) -> (u16, u16) {
    let cells = tui::cells(text);
    let edge = |column: usize| {
        cells
            .get(column)
            .is_some_and(|c| matches!(c, ' ' | '│' | '┃' | '║'))
    };
    let (mut from, mut to) = (start as usize, (end as usize).min(cells.len()));
    while from < to && edge(from) {
        from += 1;
    }
    while to > from && edge(to - 1) {
        to -= 1;
    }
    if from >= to {
        return (start, end);
    }
    (from as u16, to as u16)
}

/// Colors for a hovered seek bar (empty strings without color).
struct BarColors {
    /// Already played, and staying played.
    played: String,
    /// Between the playhead and the mouse: what a click skips or rewinds.
    preview: String,
    /// Not played.
    track: String,
    /// The knob under the mouse.
    knob: String,
    /// The time label showing the hovered spot.
    label: String,
}

impl BarColors {
    fn new(theme: &Theme) -> Self {
        if !theme.enabled {
            return Self {
                played: String::new(),
                preview: String::new(),
                track: String::new(),
                knob: "\x1b[1m".into(),
                label: "\x1b[1m".into(),
            };
        }
        let white = crate::theme::Rgb::new(255, 255, 255);
        Self {
            played: theme.accent.fg(),
            preview: theme.accent.lerp(theme.muted, 0.55).fg(),
            track: theme.dim.fg(),
            knob: format!("\x1b[1m{}", theme.accent.lerp(white, 0.35).fg()),
            label: format!("\x1b[1m{}", theme.accent.fg()),
        }
    }
}

/// Where the mouse is on a seek bar.
struct BarHover<'a> {
    /// The hovered cell, counted from the bar's first column.
    cell: usize,
    /// The time at that cell, shown in place of the position after the bar.
    label: Option<&'a str>,
    colors: BarColors,
}

/// Re-render a seek bar under the mouse: the bar's own (shimmer) colors are
/// dropped inside `[region.start, region.end)` and it is redrawn with a knob
/// (`●`) on the hovered cell, the played part up to the knob or the playhead,
/// and the stretch between them in the preview color. The first time after
/// the bar (`1:23` in `1:23 / 3:45`) becomes the hovered time, right-aligned
/// in the same columns so nothing moves. No background fill.
fn paint_bar_span(raw_text: &str, width: usize, region: &Region, hover: &BarHover) -> String {
    let (fitted, _) = tui::layout(raw_text, width, None);
    let cells = tui::cells(&fitted);
    let (start, end) = (
        region.start as usize,
        (region.end as usize).min(cells.len()),
    );
    // The playhead, read off the bar itself: `━`/`╸` are played cells.
    let filled = cells[start.min(end)..end]
        .iter()
        .filter(|c| matches!(c, '━' | '╸'))
        .count();
    // The position label: the first word after the bar, keeping one blank
    // between it and the bar; the hovered time is fitted into those columns.
    let field = hover.label.and_then(|label| {
        let word = (end..cells.len()).find(|&c| cells[c] != ' ')?;
        let word_end = (word..cells.len())
            .find(|&c| cells[c] == ' ')
            .unwrap_or(cells.len());
        let from = (end + 1).min(word);
        let text: String = cells[word..word_end].iter().collect();
        let fits = display_width(label) <= word_end - from;
        (text.contains(':') && fits).then(|| {
            let padded = format!("{label:>width$}", width = word_end - from);
            (from, word_end, padded.chars().collect::<Vec<_>>())
        })
    });
    let knob = hover.cell.min(end.saturating_sub(start).saturating_sub(1));

    let colors = &hover.colors;
    let mut out = String::with_capacity(fitted.len() + 128);
    // SGR codes since the last reset: the line's own style at this point,
    // restored after the bar and the label.
    let mut style = String::new();
    let mut chars = fitted.chars().peekable();
    let mut col = 0usize;
    let mut zone = None::<bool>; // Some(true) in the bar, Some(false) in the label
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            let mut seq = String::from("\x1b");
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    seq.push('[');
                    for next in chars.by_ref() {
                        seq.push(next);
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    seq.push(']');
                    for next in chars.by_ref() {
                        seq.push(next);
                        if next == '\x07' {
                            break;
                        }
                    }
                }
                Some(_) => seq.push(chars.next().unwrap_or_default()),
                None => {}
            }
            let sgr = seq.ends_with('m') && seq.starts_with("\x1b[");
            if sgr {
                if seq == "\x1b[0m" || seq == "\x1b[m" {
                    style.clear();
                } else {
                    style.push_str(&seq);
                }
            }
            match zone {
                // The bar paints every cell itself.
                Some(true) => {}
                // The label keeps its color over the line's own codes.
                Some(false) => {
                    out.push_str(&seq);
                    if sgr {
                        out.push_str(&colors.label);
                    }
                }
                None => out.push_str(&seq),
            }
            continue;
        }
        let in_bar = col >= start && col < end;
        let in_label = field
            .as_ref()
            .is_some_and(|(from, to, _)| col >= *from && col < *to);
        let now = if in_bar {
            Some(true)
        } else if in_label {
            Some(false)
        } else {
            None
        };
        if now != zone {
            if zone.is_some() {
                out.push_str("\x1b[0m");
                out.push_str(&style);
            }
            if now == Some(false) {
                out.push_str(&colors.label);
            }
            zone = now;
        }
        match zone {
            Some(true) => {
                let cell = col - start;
                let (sgr, glyph) = if cell == knob {
                    (&colors.knob, '●')
                } else if cell < knob.min(filled) {
                    (&colors.played, '━')
                } else if cell < knob.max(filled) {
                    // Ahead of the playhead up to the knob, or played but
                    // behind the knob (a click rewinds over it).
                    (&colors.preview, '━')
                } else {
                    (&colors.track, '─')
                };
                out.push_str(sgr);
                out.push(glyph);
                // Each cell sets its own color; drop the knob's bold.
                if cell == knob {
                    out.push_str("\x1b[22m");
                }
            }
            Some(false) => {
                let (from, _, label) = field.as_ref().expect("in the label");
                out.push(label[col - from]);
            }
            None => out.push(c),
        }
        col += tui::visible_width(&c.to_string());
        if col >= width {
            break;
        }
    }
    out.push_str("\x1b[0m");
    out
}

/// Animation frame for view headers: a 1.8 s shimmer sweep every 10 s,
/// solid in between (0).
fn welcome_tick(started: Instant) -> u64 {
    let phase = (started.elapsed().as_millis() / 50) % 200;
    if phase < 36 { phase as u64 * 2 + 1 } else { 0 }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Scroll the transcript by `delta` lines (negative is up).
fn scroll(state: &mut UiState, delta: i64) {
    let total: usize = state.items.iter().map(|item| item.lines().len()).sum();
    let avail = state.transcript_rows as usize;
    let max_start = total.saturating_sub(avail);
    let current = state.pinned.unwrap_or(max_start) as i64;
    let next = (current + delta).clamp(0, max_start as i64) as usize;
    if max_start == 0 || next >= max_start {
        // At the bottom of the view: follow the latest output again.
        state.pinned = None;
    } else {
        state.pinned = Some(next);
    }
}

fn history_step(state: &mut UiState, up: bool) {
    if state.history.is_empty() {
        return;
    }
    let len = state.history.len();
    let next = match (state.hist_idx, up) {
        (None, true) => Some(len - 1),
        (None, false) => None,
        (Some(0), true) => Some(0),
        (Some(i), true) => Some(i - 1),
        (Some(i), false) if i + 1 < len => Some(i + 1),
        (Some(_), false) => None,
    };
    state.hist_idx = next;
    match next {
        Some(i) => state.input.set(state.history[i].clone()),
        None => state.input.clear(),
    }
}

fn complete(state: &mut UiState) {
    if !state.menu.selectable() {
        return;
    }
    match state.menu.items.get(state.menu.selected).cloned() {
        Some(MenuItem::Command(spec)) => state.input.set(format!("/{} ", spec.name)),
        Some(MenuItem::User(user)) => state.input.set(format!("@{} ", user.username)),
        Some(MenuItem::Track { track, .. }) => {
            state
                .input
                .set(format!("{} {}", track.artist(), track.title));
        }
        _ => {}
    }
}

fn remember(state: &mut UiState, line: &str) {
    if state.history.last().map(String::as_str) != Some(line) {
        state.history.push(line.to_string());
        if state.history.len() > 200 {
            state.history.remove(0);
        }
    }
    state.hist_idx = None;
}

/// Enter at the prompt (or a click on a menu row).
fn submit(state: &mut UiState) -> Option<Job> {
    let text = state.input.text.trim().to_string();
    state.shortcuts = false;
    if state.menu.selectable() && state.menu.text == state.input.text {
        let selected = state
            .menu
            .selected
            .min(state.menu.items.len().saturating_sub(1));
        match state.menu.items.get(selected).cloned() {
            Some(MenuItem::Command(spec)) => {
                if spec.requires_arg() {
                    state.input.set(format!("/{} ", spec.name));
                    return None;
                }
                let line = format!("/{}", spec.name);
                remember(state, &line);
                state.input.clear();
                return Some(Job::Line(line));
            }
            Some(MenuItem::User(user)) => {
                remember(state, &text);
                state.input.clear();
                return Some(Job::Action(Action::Profile(super::user_handle(&user))));
            }
            Some(MenuItem::Track { .. }) => {
                let tracks: Vec<Track> = state
                    .menu
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        MenuItem::Track { track, .. } => Some((**track).clone()),
                        _ => None,
                    })
                    .collect();
                let start = state.menu.items[..selected]
                    .iter()
                    .filter(|item| matches!(item, MenuItem::Track { .. }))
                    .count();
                remember(state, &text);
                state.input.clear();
                return Some(Job::PlayTracks { tracks, start });
            }
            Some(MenuItem::SearchAll(query)) => {
                remember(state, &text);
                state.input.clear();
                return Some(Job::Line(format!("/search {query}")));
            }
            _ => {}
        }
    }
    if text.is_empty() {
        return None;
    }
    remember(state, &text);
    state.input.clear();
    Some(Job::Line(text))
}

/// Move the input cursor to display column `col` of the text.
fn place_cursor(input: &mut ChatInput, col: usize) {
    let mut used = 0usize;
    for (index, c) in input.text.char_indices() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > col {
            input.cursor = index;
            return;
        }
        used += w;
    }
    input.cursor = input.text.len();
}

// --------------------------------------------------------------- the loop

impl Shell {
    /// Output sink for UI mode.
    pub(super) fn ui_push(&self, item: Item) -> bool {
        match &self.ui {
            Some(ui) => {
                lock(ui).push(item);
                true
            }
            None => false,
        }
    }

    /// Open a fresh full view in the UI: clears whatever was below the tab
    /// bar, opens at the view's top, and highlights `tab` in the tab bar.
    pub(super) fn begin_view(&self, tab: &str) {
        if let Some(ui) = &self.ui {
            begin_view(ui, tab);
        }
    }

    /// A short pop-up note (toast above the prompt) — never appends lines.
    pub(super) fn note(&self, message: impl Into<String>) {
        if let Some(ui) = &self.ui {
            toast(ui, message);
        }
    }

    /// Mark a full-view command (search, playlists, genres, profile, …) before
    /// it runs so its first printed output replaces the old view and opens at
    /// the top. One-line commands (`vol`, `pause`, `now`, …) are left alone.
    fn prepare_line_view(&self, line: &str) {
        if self.ui.is_none() {
            return;
        }
        let trimmed = line.trim().trim_start_matches('/').trim_start();
        let (word, rest) = split_command(trimmed);
        let spec = find_command(word);
        let canonical = spec.map(|s| s.name).unwrap_or(word);
        // Multi-word free text (not a slash command) routes to search.
        let is_search_text = spec.is_none() || canonical == "search";
        let tab = match canonical {
            "home" => "home",
            "trending" => "trending",
            "explore" => "explore",
            "likes" if rest.trim().is_empty() => "likes",
            "help" => "help",
            "profile" if rest.trim().is_empty() => "profile",
            "search" | "find" | "stream" | "playlists" | "genres" | "genre" | "mix" | "open"
            | "profile" | "followers" | "following" | "tracks" | "top" | "albums" | "spotlight"
            | "history" | "info" | "comments" | "likers" | "reposters" | "appears" | "alt"
            | "cover" | "suggest" | "settings" | "themes" | "queue" | "live" | "account"
            | "whoami" => "",
            _ if is_search_text => "",
            _ => return, // one-line / control commands do not clear the view
        };
        // `more` appends to the current list: only reset when at top (begin_view
        // keeps the list intact for append helpers if we don't clear here).
        if canonical == "more" {
            return;
        }
        // When `history clear` is run, it's a one-line confirmation.
        if canonical == "history" && matches!(rest.trim(), "clear" | "reset") {
            return;
        }
        self.begin_view(tab);
    }

    async fn run_job(&mut self, job: Job) -> Result<Control> {
        match job {
            Job::Line(text) => {
                let routed = route_line(&text);
                self.prepare_line_view(&routed);
                self.dispatch(&routed).await
            }
            Job::ViewTab(name) => {
                self.begin_view(&name);
                self.dispatch(&name).await
            }
            Job::Command(text) => {
                self.prepare_line_view(&text);
                self.dispatch(&text).await
            }
            Job::Action(action) => self.run_action(action).await.map(|()| Control::Continue),
            Job::Enqueue(track) => {
                let title = track.title.clone();
                self.playback.send(PlaybackCmd::Enqueue(track));
                if let Some(ui) = &self.ui {
                    toast(ui, format!("+ queued “{title}”"));
                }
                Ok(Control::Continue)
            }
            Job::PlayTracks { tracks, start } => {
                let Some(track) = tracks.get(start).cloned() else {
                    return Ok(Control::Continue);
                };
                self.note(format!("▶ {} — {}", track.title, track.artist()));
                self.entries = classify_entries(tracks.clone());
                self.kind = ListKind::Tracks;
                self.title = "suggestions".into();
                self.last_selected = Some(start);
                self.playback.send(PlaybackCmd::SetQueue { tracks, start });
                self.wait_for_track(track.id).await;
                Ok(Control::Continue)
            }
        }
    }

    async fn run_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Play { list, index } => {
                let Some(entry) = list.entries.get(index) else {
                    return Ok(());
                };
                // Clicking a song pops up a short note rather than adding
                // lines under the list (or clearing the view).
                self.note(format!(
                    "▶ {} — {}",
                    entry.track.title,
                    entry.track.artist()
                ));
                self.entries = list.entries.clone();
                self.kind = ListKind::Tracks;
                self.title = list.title.clone();
                self.play_entry(index).await?;
                self.note(format!(
                    "▶ {} — {}",
                    self.playback
                        .snapshot()
                        .now_playing
                        .as_ref()
                        .map(|t| t.title.as_str())
                        .unwrap_or(&entry.track.title),
                    entry.track.artist()
                ));
                Ok(())
            }
            Action::OpenPlaylist { id, title } => {
                self.begin_view("");
                self.note(format!("open “{title}”"));
                self.open_playlist(id).await
            }
            Action::Profile(name) => {
                self.begin_view("");
                self.profile_page(&name).await
            }
            Action::Run(line) => {
                let command = line.trim_start_matches('/');
                // Clicking a tab-like action from a panel (e.g. home section
                // header) opens a fresh view rather than echoing lines.
                self.prepare_line_view(command);
                if matches!(
                    find_command(command.split_whitespace().next().unwrap_or("")).map(|s| s.name),
                    Some("trending" | "explore" | "home" | "likes" | "help" | "profile")
                ) {
                    self.begin_view(command);
                }
                self.dispatch(&line).await.map(|_| ())
            }
            Action::Insert(_) => Ok(()),
        }
    }
}

/// The interactive shell: take the terminal, run jobs until quit, give the
/// terminal back.
pub(super) async fn run_interactive(shell: &mut Shell, initial: Initial) -> Result<()> {
    let Some(ui) = shell.ui.clone() else {
        return Ok(());
    };
    let env = Env {
        theme: Arc::clone(&shell.theme_shared),
        playback: shell.playback.clone(),
        client: shell.client.clone(),
        likes: Arc::clone(&shell.likes_cache),
        suggestions: Arc::clone(&shell.suggestions_enabled),
        shimmer: Arc::clone(&shell.shimmer_enabled),
        player_bar: Arc::clone(&shell.player_enabled),
        mouse: Arc::clone(&shell.mouse_enabled),
    };
    let mut app = App::new(Arc::clone(&ui), env)?;

    set_account(&ui, shell.account_name());
    {
        let mut state = lock(&ui);
        match initial {
            Initial::None => {
                if shell.home_enabled.load(Ordering::Relaxed) {
                    state.queue.push_back(Job::ViewTab("home".into()));
                }
            }
            Initial::Query(query) => state.queue.push_back(Job::Line(query)),
            Initial::Track(track) => state.queue.push_back(Job::PlayTracks {
                tracks: vec![*track],
                start: 0,
            }),
            Initial::Command(command) => state.queue.push_back(Job::Line(format!("/{command}"))),
        }
    }

    let result = loop {
        let Some(job) = app.next_job().await else {
            break Ok(());
        };
        // View jobs pin their own top; one-line replies do not move scrolling.
        if matches!(job, Job::ViewTab(_)) {
            lock(&ui).pinned = None;
        }
        let result = app.drive(shell.run_job(job)).await;
        end_view(&ui);
        shell.check_session();
        match result {
            Ok(Control::Quit) => break Ok(()),
            Ok(Control::Continue) => {}
            Err(err) => shell.error(&err.to_string()),
        }
    };
    app.leave();
    WIDTH_LIMIT.store(usize::MAX, Ordering::Relaxed);
    let snapshot = shell.playback.snapshot();
    let theme = shell.theme;
    match &snapshot.now_playing {
        Some(track) => println!(
            "{} {} {}",
            theme.accent("✻"),
            theme.bold("soundcli"),
            theme.dim(&format!(
                "· stopped “{} — {}” · `scl` then /restore to pick up where you left off",
                track.title,
                track.artist()
            ))
        ),
        None => println!("{} {}", theme.accent("✻"), theme.dim("soundcli · see you")),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Theme {
        Theme {
            enabled: false,
            ..Theme::default()
        }
    }

    #[test]
    fn every_command_name_and_alias_is_unique() {
        let mut seen = std::collections::HashSet::new();
        for spec in COMMANDS {
            assert!(seen.insert(spec.name), "duplicate {}", spec.name);
            for alias in spec.aliases {
                assert!(seen.insert(alias), "duplicate alias {alias}");
            }
        }
    }

    #[test]
    fn routing_keeps_song_titles_out_of_commands() {
        assert_eq!(route_line("queue"), "queue");
        assert_eq!(route_line("home sweet home"), "search home sweet home");
        assert_eq!(route_line("like a prayer"), "search like a prayer");
        assert_eq!(route_line("play nujabes"), "play nujabes");
        assert_eq!(route_line("likes"), "likes");
        assert_eq!(route_line("likes @someone"), "likes @someone");
        assert_eq!(
            route_line("tracks of my tears"),
            "search tracks of my tears"
        );
        assert_eq!(route_line("/home sweet"), "/home sweet");
        assert_eq!(route_line("@artist"), "@artist");
        assert_eq!(route_line("Queue"), "Queue");
        assert_eq!(route_line("aruarian dance"), "search aruarian dance");
    }

    #[test]
    fn routing_plays_links() {
        assert_eq!(
            route_line("https://soundcloud.com/a/b"),
            "play https://soundcloud.com/a/b"
        );
        assert_eq!(
            route_line("soundcloud.com/a/b"),
            "play https://soundcloud.com/a/b"
        );
    }

    #[test]
    fn intent_classifies_prompt_text() {
        assert_eq!(intent(""), Intent::Empty);
        assert_eq!(intent("/se"), Intent::CommandPrefix("se".into()));
        assert!(matches!(intent("/search x"), Intent::CommandArgs(spec) if spec.name == "search"));
        assert_eq!(intent("/nope x"), Intent::UnknownSlash);
        assert_eq!(intent("@nuj"), Intent::User("nuj".into()));
        assert!(matches!(intent("next"), Intent::Command(spec) if spec.name == "next"));
        assert_eq!(intent("nujabes"), Intent::Search("nujabes".into()));
        assert_eq!(intent("https://soundcloud.com/x"), Intent::Url);
    }

    #[test]
    fn command_menu_ignores_mid_word_description_hits() {
        let names: Vec<&str> = command_matches("se").iter().map(|spec| spec.name).collect();
        assert!(
            names.starts_with(&["search", "seek", "settings"]),
            "{names:?}"
        );
        assert!(!names.contains(&"web"), "{names:?}");
        assert!(!names.contains(&"pause"), "{names:?}");
        // Three letters reach descriptions by word: "vol" → "set the volume".
        let names: Vec<&str> = command_matches("volu")
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(names.first(), Some(&"vol"), "{names:?}");
    }

    #[test]
    fn command_menu_ranks_prefixes_first_and_is_not_capped() {
        let all = command_matches("");
        assert_eq!(all.len(), COMMANDS.len() - MENU_HIDDEN.len());
        assert!(
            !all.iter().any(|spec| spec.name == "theme"),
            "themes covers it"
        );
        let p = command_matches("p");
        assert_eq!(p[0].name, "play");
        assert!(p.iter().take_while(|s| s.name.starts_with('p')).count() >= 5);
        let skip = command_matches("skip");
        assert_eq!(skip[0].name, "next", "aliases match too");
    }

    #[test]
    fn submit_runs_a_command_or_fills_its_argument() {
        let mut state = UiState::default();
        state.input.set("/sea".into());
        state.menu.text = state.input.text.clone();
        state.menu.kind = MenuKind::Commands;
        state.menu.items = command_matches("sea")
            .into_iter()
            .map(MenuItem::Command)
            .collect();
        assert!(submit(&mut state).is_none(), "search needs a query");
        assert_eq!(state.input.text, "/search ");

        state.input.set("/que".into());
        state.menu.text = state.input.text.clone();
        state.menu.items = command_matches("que")
            .into_iter()
            .map(MenuItem::Command)
            .collect();
        match submit(&mut state) {
            Some(Job::Line(line)) => assert_eq!(line, "/queue"),
            _ => panic!("queue runs directly"),
        }
        assert!(state.input.text.is_empty());
    }

    #[test]
    fn submit_searches_by_default_and_plays_a_picked_suggestion() {
        let mut state = UiState::default();
        state.input.set("nujabes".into());
        state.menu.text = "nujabes".into();
        state.menu.kind = MenuKind::Tracks;
        let track = |id| Track {
            id,
            title: format!("t{id}"),
            ..Default::default()
        };
        state.menu.items = vec![
            MenuItem::SearchAll("nujabes".into()),
            MenuItem::Track {
                track: Box::new(track(1)),
                liked: false,
            },
            MenuItem::Track {
                track: Box::new(track(2)),
                liked: false,
            },
        ];
        // The default highlight is the search, loaded or not.
        match submit(&mut state) {
            Some(Job::Line(line)) => assert_eq!(line, "/search nujabes"),
            _ => panic!("expected a search line"),
        }
        state.input.set("nujabes".into());
        state.menu.selected = 2;
        match submit(&mut state) {
            Some(Job::PlayTracks { tracks, start }) => {
                assert_eq!(tracks.len(), 2);
                assert_eq!(start, 1);
            }
            _ => panic!("expected playback"),
        }
    }

    #[test]
    fn history_walks_back_and_forth() {
        let mut state = UiState::default();
        remember(&mut state, "a");
        remember(&mut state, "b");
        remember(&mut state, "b");
        assert_eq!(state.history, vec!["a", "b"]);
        history_step(&mut state, true);
        assert_eq!(state.input.text, "b");
        history_step(&mut state, true);
        assert_eq!(state.input.text, "a");
        history_step(&mut state, false);
        assert_eq!(state.input.text, "b");
        history_step(&mut state, false);
        assert_eq!(state.input.text, "");
    }

    #[test]
    fn prompt_box_fits_the_width_and_shows_the_cursor() {
        let theme = plain();
        let mut input = ChatInput::default();
        input.set("hello".into());
        input.left();
        let (lines, _) = prompt_lines(&theme, &input, 40, false);
        for line in &lines {
            assert_eq!(tui::visible_width(line), 40, "{line:?}");
        }
        assert!(lines[1].contains("hell[o]"), "{:?}", lines[1]);
        let long: String = "x".repeat(200);
        input.set(long);
        let (lines, _) = prompt_lines(&theme, &input, 40, false);
        assert_eq!(tui::visible_width(&lines[1]), 40);
    }

    #[test]
    fn player_line_marks_every_control_and_fits() {
        let _scope = tui::HitScope::enable();
        let theme = plain();
        let snapshot = PlayerSnapshot {
            now_playing: Some(Track {
                id: 1,
                title: "A very long title that will not fit in the bar".into(),
                ..Default::default()
            }),
            playing: true,
            position: 30.0,
            duration: 120.0,
            volume: 50.0,
            ..Default::default()
        };
        for width in [40usize, 60, 80, 140] {
            let line = player_line(&theme, &snapshot, width, 0, false, false);
            let (row, spans) = tui::layout(&line, width, None);
            assert_eq!(tui::visible_width(&row), width);
            assert!(
                tui::visible_width(&tui::strip_hits(&line)) <= width,
                "width {width}: {line:?}"
            );
            let ids: Vec<u32> = spans.iter().map(|s| s.id).collect();
            for id in [P_TITLE, P_PREV, P_TOGGLE, P_NEXT] {
                assert!(ids.contains(&id), "width {width} misses {id}");
            }
            if width >= 80 {
                for span in &spans {
                    if span.id == P_SEEK {
                        assert_eq!(span.kind, SpanKind::Bar, "seek bar uses line highlight");
                    } else {
                        assert_eq!(
                            span.kind,
                            SpanKind::Button,
                            "control {} highlights its text",
                            span.id
                        );
                    }
                }
                for id in [P_SEEK, P_SHUFFLE, P_REPEAT, P_VOL_DOWN, P_VOL_UP] {
                    assert!(ids.contains(&id), "width {width} misses {id}");
                }
            }
        }
    }

    #[test]
    fn idle_player_line_shows_the_engine_status() {
        let theme = plain();
        let snapshot = PlayerSnapshot {
            status: "mpv unavailable: not found — install with: brew install mpv".into(),
            ..Default::default()
        };
        let line = player_line(&theme, &snapshot, 100, 0, false, true);
        assert!(line.contains("mpv unavailable"));
    }

    #[test]
    fn tab_bar_has_five_chips_and_marks_active() {
        let _scope = tui::HitScope::enable();
        let theme = Theme {
            enabled: true,
            ..Theme::default()
        };
        let text = tab_bar_line(&theme, 100, "explore", Some("me"));
        let (_, spans) = tui::layout(&text, 100, None);
        assert_eq!(spans.len(), WELCOME_CHIPS.len());
        for span in &spans {
            assert_eq!(span.kind, SpanKind::Row);
        }
        assert!(text.contains("@me"));
    }

    #[test]
    fn new_views_replace_below_tab_bar_and_open_at_top() {
        let ui: SharedUi = Arc::new(Mutex::new(UiState::default()));
        begin_view(&ui, "home");
        push(&ui, Item::text("home line 1\nhome line 2"));
        // A second view replaces the first rather than stacking below it.
        begin_view(&ui, "likes");
        push(&ui, Item::text("likes line 1"));
        {
            let state = lock(&ui);
            assert_eq!(state.active_tab, "likes");
            assert_eq!(state.items.len(), 1);
            assert_eq!(state.items[0].lines(), ["likes line 1"]);
            assert_eq!(state.pinned, Some(0));
        }
        // One-line replies append without clearing the open view.
        push(&ui, Item::text("✓ volume 60%"));
        {
            let state = lock(&ui);
            assert_eq!(state.items.len(), 2);
        }
        // Clicking a song only sets a toast (handled by Shell::note).
        toast(&ui, "▶ song — artist");
        assert_eq!(lock(&ui).items.len(), 2);
    }

    #[test]
    fn the_tab_bar_never_overflows() {
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        for width in [120, 80, 70, 60, 50, 40, 20] {
            let line = tab_bar_line(&theme, width, "home", Some("someone-long-handle"));
            let plain = tui::cells(&line);
            let used = plain.iter().rposition(|c| *c != ' ').map_or(0, |i| i + 1);
            assert!(
                used <= width,
                "{width}: {used} columns: {:?}",
                plain.iter().collect::<String>()
            );
        }
    }

    #[test]
    fn row_hover_skips_the_panel_borders() {
        let row = "│ ·  Aruarian Dance — Nujabes   2:57 │ x";
        let cells = tui::cells(row);
        let end = cells.iter().rposition(|c| *c == '│').unwrap() as u16 + 1;
        let (from, to) = text_span(row, 0, end);
        let text: String = cells[from as usize..to as usize].iter().collect();
        assert_eq!(text, "·  Aruarian Dance — Nujabes   2:57");
        // All blanks: keep the span as it was.
        assert_eq!(text_span("│   │", 0, 5), (0, 5));
    }

    #[test]
    fn a_command_that_only_opens_a_page_keeps_the_view_under_it() {
        let ui: SharedUi = Arc::new(Mutex::new(UiState::default()));
        begin_view(&ui, "likes");
        push(&ui, Item::text("likes line 1\nlikes line 2"));
        end_view(&ui);
        lock(&ui).pinned = Some(1);
        // `settings` begins a view but only opens a page: nothing is pushed.
        begin_view(&ui, "");
        drop(Page::open(&ui));
        end_view(&ui);
        let state = lock(&ui);
        assert_eq!(state.items.len(), 1, "the likes view is still there");
        assert_eq!(state.items[0].lines(), ["likes line 1", "likes line 2"]);
        assert_eq!(state.active_tab, "likes");
        assert_eq!(state.pinned, Some(1));
        assert!(!state.top_next, "a later one-line reply must not wipe it");
    }

    /// The visible text of a styled line.
    fn visible_text(line: &str) -> String {
        tui::cells(line)
            .into_iter()
            .filter(|c| *c != '\0')
            .collect()
    }

    fn seek_region(raw: &str, width: usize) -> Region {
        let (_, spans) = tui::layout(raw, width, None);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].kind, SpanKind::Bar);
        Region {
            row: 0,
            start: spans[0].start,
            end: spans[0].end,
            target: Target::Player(P_SEEK),
            kind: SpanKind::Bar,
        }
    }

    #[test]
    fn the_seek_knob_follows_the_mouse_and_shows_the_time_there() {
        let _scope = tui::HitScope::enable();
        let theme = Theme {
            enabled: true,
            ..Theme::default()
        };
        // Played to 3 of 10 cells; the label after it is the position.
        let raw = format!(
            "x {} {} y",
            tui::bar(P_SEEK, &progress_bar(&theme, 0.3, 10, None)),
            theme.dim("1:00 / 3:20")
        );
        let region = seek_region(&raw, 40);
        let paint = |cell, label| {
            paint_bar_span(
                &raw,
                40,
                &region,
                &BarHover {
                    cell,
                    label,
                    colors: BarColors::new(&theme),
                },
            )
        };
        // Ahead of the playhead: played, then the preview up to the knob.
        let ahead = paint(6, Some("2:10"));
        assert_eq!(
            visible_text(&ahead).trim_end(),
            "x ━━━━━━●─── 2:10 / 3:20 y"
        );
        // Behind it: played up to the knob, a click rewinds the rest.
        let behind = paint(1, Some("0:30"));
        assert_eq!(
            visible_text(&behind).trim_end(),
            "x ━●━─────── 0:30 / 3:20 y"
        );
        // The knob moves with the mouse; nothing else on the line moves.
        assert_ne!(visible_text(&ahead), visible_text(&paint(7, Some("2:30"))));
        for out in [&ahead, &behind] {
            assert_eq!(tui::visible_width(out), 40);
            assert!(!out.contains("48;2"), "no background: {out:?}");
        }
        // The text after the label keeps its own (dim) color.
        let dim = format!("\x1b[38;2;{};{};{}m", theme.dim.r, theme.dim.g, theme.dim.b);
        let tail = &ahead[ahead.find("2:10").unwrap()..];
        assert!(tail.contains(&format!("{dim} / 3:20")), "{tail:?}");
    }

    #[test]
    fn a_longer_hover_time_never_shifts_the_line() {
        let _scope = tui::HitScope::enable();
        let theme = Theme {
            enabled: false,
            ..Theme::default()
        };
        // A 12-minute track at 0:05: the position is padded to the
        // duration's width, so "12:00" fits without pushing the line.
        assert_eq!(position_label(5.0, 730.0), " 0:05 / 12:10");
        let raw = format!(
            "{} {}  ⇄",
            tui::bar(P_SEEK, &progress_bar(&theme, 0.0, 10, None)),
            position_label(5.0, 730.0)
        );
        let region = seek_region(&raw, 30);
        let out = paint_bar_span(
            &raw,
            30,
            &region,
            &BarHover {
                cell: 9,
                label: Some("12:00"),
                colors: BarColors::new(&theme),
            },
        );
        assert_eq!(visible_text(&out).trim_end(), "━━━━━━━━━● 12:00 / 12:10  ⇄");
        // No room even then: the position stays as it was.
        let out = paint_bar_span(
            &raw,
            30,
            &region,
            &BarHover {
                cell: 9,
                label: Some("1:12:00"),
                colors: BarColors::new(&theme),
            },
        );
        assert_eq!(visible_text(&out).trim_end(), "━━━━━━━━━●  0:05 / 12:10  ⇄");
    }

    #[test]
    fn dynamic_items_rerender_only_when_the_key_changes() {
        use std::sync::atomic::AtomicUsize;
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut item = Item::dynamic(move |ctx| {
            counter.fetch_add(1, Ordering::Relaxed);
            format!("w={}\n", ctx.width)
        });
        let ctx = |width| Ctx {
            theme: plain(),
            width,
            height: 10,
            current: None,
            tick: 5,
            account_gen: 0,
        };
        item.refresh(&ctx(50));
        item.refresh(&ctx(50));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(item.lines(), ["w=50"]);
        item.refresh(&ctx(60));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn scrolling_pins_and_returns_to_the_tail() {
        let mut state = UiState::default();
        for i in 0..50 {
            state.push(Item::text(&format!("line {i}")));
        }
        state.transcript_rows = 10;
        scroll(&mut state, -5);
        assert_eq!(state.pinned, Some(35));
        scroll(&mut state, 100);
        assert_eq!(state.pinned, None, "scrolling past the end follows again");
        scroll(&mut state, -1000);
        assert_eq!(state.pinned, Some(0));
    }

    #[test]
    fn place_cursor_maps_columns_to_byte_offsets() {
        let mut input = ChatInput::default();
        input.set("aé日b".into());
        place_cursor(&mut input, 2);
        assert_eq!(&input.text[..input.cursor], "aé");
        place_cursor(&mut input, 3);
        assert_eq!(&input.text[..input.cursor], "aé", "inside a wide char");
        place_cursor(&mut input, 99);
        assert_eq!(input.cursor, input.text.len());
    }

    #[test]
    fn spinner_glyph_sweeps_back_and_forth() {
        let glyphs: Vec<&str> = (0..20).map(spin_glyph).collect();
        assert!(glyphs.contains(&"✽"));
        assert_eq!(glyphs[0], "·");
    }

    #[test]
    fn menu_rows_fit_the_width() {
        let theme = plain();
        let spec = find_command("search").unwrap();
        for width in [30usize, 60, 120] {
            let row = menu_row(&theme, &MenuItem::Command(spec), true, width);
            assert!(tui::visible_width(&row) <= width, "{row:?}");
        }
    }
}

#[cfg(test)]
mod toggle_icon_tests {
    use super::*;

    fn plain_text(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&n) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') {
                    chars.next();
                    for n in chars.by_ref() {
                        if n == '\x07' {
                            break;
                        }
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
    #[test]
    fn toggle_button_swaps_pause_and_play_icons() {
        let _scope = tui::HitScope::enable();
        let theme = Theme {
            enabled: true,
            ..Theme::default()
        };
        let base = PlayerSnapshot {
            now_playing: Some(Track {
                id: 1,
                title: "song".into(),
                ..Default::default()
            }),
            playing: true,
            paused: false,
            duration: 100.0,
            position: 10.0,
            ..Default::default()
        };
        let playing = player_line(&theme, &base, 100, 0, false, false);
        let plain_playing = plain_text(&playing);
        assert!(
            plain_playing.contains("⏮  ⏸  ⏭"),
            "playing: {plain_playing}"
        );
        let paused_snap = PlayerSnapshot {
            paused: true,
            playing: false,
            ..base
        };
        let paused_line = player_line(&theme, &paused_snap, 100, 0, false, false);
        let plain_paused = plain_text(&paused_line);
        assert!(plain_paused.contains("⏮  ▶  ⏭"), "paused: {plain_paused}");
    }
}
