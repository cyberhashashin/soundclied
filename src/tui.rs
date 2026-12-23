//! Terminal primitives for the full-screen, mouse-aware shell.
//!
//! Renderers stay plain `String`-producing functions. A clickable region is
//! marked in-band with an OSC 8 hyperlink whose URI is `scl:<id>`: [`hit`]
//! wraps text in one, and [`layout`] strips the markers again while recording
//! which display columns each id covers. Markers are only emitted while a
//! [`HitScope`] is alive on the current thread (the interactive UI), so piped
//! output and the pure-renderer tests see exactly the text they always did.
//!
//! [`Screen`] owns the terminal while the UI runs: raw mode, the alternate
//! screen, mouse capture, bracketed paste and auto-wrap off. Frames are whole
//! screens of pre-fitted rows; only rows that changed since the last frame
//! are written, inside one synchronized update, so there is no flicker and
//! there is exactly one writer.

use std::cell::Cell;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
};
use crossterm::terminal::{
    self, DisableLineWrap, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{cursor, execute};
use unicode_width::UnicodeWidthChar;

thread_local! {
    static HITS: Cell<bool> = const { Cell::new(false) };
}

/// While alive, [`hit`] emits markers on this thread. Restores the previous
/// state on drop, so scopes nest.
pub struct HitScope {
    previous: bool,
}

impl HitScope {
    pub fn enable() -> Self {
        let previous = HITS.with(|flag| flag.replace(true));
        Self { previous }
    }
}

impl Drop for HitScope {
    fn drop(&mut self) {
        HITS.with(|flag| flag.set(self.previous));
    }
}

/// Whether [`hit`] currently emits markers.
pub fn hits_enabled() -> bool {
    HITS.with(Cell::get)
}

const HIT_OPEN: &str = "\x1b]8;;scl:";
const HIT_CLOSE: &str = "\x1b]8;;\x07";

/// Mark `text` as the clickable region `id`. Plain `text` outside a
/// [`HitScope`].
pub fn hit(id: u32, text: &str) -> String {
    if !hits_enabled() || text.is_empty() {
        return text.to_string();
    }
    format!("{HIT_OPEN}{id}\x07{text}{HIT_CLOSE}")
}

/// [`hit`] for a renderer line that ends in `\n`: the newline stays outside
/// the marker so the region never leaks onto the next row.
pub fn hit_line(id: u32, line: &str) -> String {
    match line.strip_suffix('\n') {
        Some(body) => format!("{}\n", hit(id, body)),
        None => hit(id, line),
    }
}

/// Mark `text` as a clickable button `id`. Like [`hit`], but hover styles
/// the button's own text instead of painting a background box.
pub fn button(id: u32, text: &str) -> String {
    if !hits_enabled() || text.is_empty() {
        return text.to_string();
    }
    format!("\x1b]8;;sclb:{id}\x07{text}{HIT_CLOSE}")
}

/// Mark `text` as a seek/progress bar `id`: hover brightens the bar line
/// itself at low intensity rather than painting a background box.
pub fn bar(id: u32, text: &str) -> String {
    if !hits_enabled() || text.is_empty() {
        return text.to_string();
    }
    format!("\x1b]8;;scls:{id}\x07{text}{HIT_CLOSE}")
}

/// Remove every hit marker (and any other OSC string), keeping the text and
/// its SGR colors. Used when UI-built text has to go to a plain stream.
pub fn strip_hits(text: &str) -> String {
    if !text.contains("\x1b]") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&']') {
            chars.next();
            skip_osc(&mut chars);
            continue;
        }
        out.push(c);
    }
    out
}

/// Consume an OSC body up to and including its terminator (BEL or ST).
fn skip_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut body = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\x07' => break,
            '\x1b' => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            _ => body.push(c),
        }
    }
    body
}

/// Display width of one char, with the same emoji-presentation rule the
/// renderers use: VS16 widens a single-column base to two columns.
fn char_width(c: char, last_base: &mut usize) -> usize {
    if c == '\u{FE0F}' {
        return usize::from(*last_base == 1);
    }
    let width = UnicodeWidthChar::width(c).unwrap_or(0);
    *last_base = width;
    width
}

/// Display width of styled text: escape sequences and markers count zero.
pub fn visible_width(text: &str) -> usize {
    layout_inner(text, usize::MAX, None, false).2
}

/// A clickable region of a laid-out row, in display columns `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u16,
    pub end: u16,
    pub id: u32,
    pub kind: SpanKind,
}

/// The visible characters of a styled line, one per display column (the
/// second column of a wide character holds `'\0'`), with the same widths
/// [`layout`] uses. For mapping span columns back to text.
pub fn cells(line: &str) -> Vec<char> {
    let mut cells = Vec::new();
    let mut last_base = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    skip_osc(&mut chars);
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        let c = if c == '\t' { ' ' } else { c };
        if c.is_control() {
            continue;
        }
        match char_width(c, &mut last_base) {
            0 => {}
            1 => cells.push(c),
            _ => {
                cells.push(c);
                cells.push('\0');
            }
        }
    }
    cells
}

/// What a clickable span represents, so hover can style it appropriately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    /// A full list/table row or panel.
    Row,
    /// A discrete button, chip, or tab: highlight its text, not a box.
    Button,
    /// A seek/progress bar: brighten the bar line itself, without a box.
    Bar,
}

/// Paint columns `[start, end)` with `on` (re-applied after every SGR inside
/// the range, since renderers reset with `ESC[0m`) and close with `off`;
/// after `off` the line's own style at that point is restored, so text past
/// the range keeps its colors even when `on` changed the foreground.
#[derive(Debug, Clone, Copy)]
pub struct Highlight<'a> {
    pub start: u16,
    pub end: u16,
    pub on: &'a str,
    pub off: &'a str,
}

/// Fit a styled line into exactly `width` display columns: keep SGR colors,
/// drop every other control sequence (cursor moves in content would corrupt
/// the frame), cut at the edge, pad with spaces and end with a reset. Returns
/// the row and its clickable spans.
pub fn layout(line: &str, width: usize, highlight: Option<&Highlight<'_>>) -> (String, Vec<Span>) {
    let (out, spans, _) = layout_inner(line, width, highlight, true);
    (out, spans)
}

fn layout_inner(
    line: &str,
    width: usize,
    highlight: Option<&Highlight<'_>>,
    pad: bool,
) -> (String, Vec<Span>, usize) {
    let mut out = String::with_capacity(line.len() + 16);
    let mut spans: Vec<Span> = Vec::new();
    let mut open: Option<(usize, u32, SpanKind)> = None;
    let mut col = 0usize;
    let mut last_base = 0usize;
    let mut lit = false;
    // SGR sequences since the last reset: the line's own style right now.
    let mut style = String::new();
    let close = |open: &mut Option<(usize, u32, SpanKind)>, spans: &mut Vec<Span>, col: usize| {
        if let Some((start, id, kind)) = open.take()
            && col > start
        {
            spans.push(Span {
                start: start.min(u16::MAX as usize) as u16,
                end: col.min(u16::MAX as usize) as u16,
                id,
                kind,
            });
        }
    };
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    let mut seq = String::from("\x1b[");
                    let mut final_byte = None;
                    for next in chars.by_ref() {
                        seq.push(next);
                        if ('\x40'..='\x7e').contains(&next) {
                            final_byte = Some(next);
                            break;
                        }
                    }
                    if final_byte == Some('m') {
                        out.push_str(&seq);
                        if seq == "\x1b[0m" || seq == "\x1b[m" {
                            style.clear();
                        } else {
                            style.push_str(&seq);
                        }
                        if lit && let Some(h) = highlight {
                            out.push_str(h.on);
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let body = skip_osc(&mut chars);
                    if let Some(uri) = body.strip_prefix("8;;") {
                        let target = uri
                            .strip_prefix("sclb:")
                            .map(|id| (id, SpanKind::Button))
                            .or_else(|| uri.strip_prefix("scls:").map(|id| (id, SpanKind::Bar)))
                            .or_else(|| uri.strip_prefix("scl:").map(|id| (id, SpanKind::Row)));
                        if let Some((id, kind)) = target {
                            close(&mut open, &mut spans, col);
                            if let Ok(id) = id.parse::<u32>() {
                                open = Some((col, id, kind));
                            }
                        } else if uri.is_empty() {
                            close(&mut open, &mut spans, col);
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        let c = if c == '\t' { ' ' } else { c };
        if c.is_control() {
            continue;
        }
        let w = char_width(c, &mut last_base);
        if col + w > width {
            break;
        }
        if let Some(h) = highlight
            && w > 0
        {
            let inside = col >= h.start as usize && col < h.end as usize;
            if inside != lit {
                if inside {
                    out.push_str(h.on);
                } else {
                    out.push_str(h.off);
                    out.push_str(&style);
                }
                lit = inside;
            }
        }
        out.push(c);
        col += w;
    }
    close(&mut open, &mut spans, col);
    if lit && let Some(h) = highlight {
        out.push_str(h.off);
    }
    if pad {
        out.push_str("\x1b[0m");
        for _ in col..width {
            out.push(' ');
        }
    }
    (out, spans, col)
}

static PANIC_HOOK: Once = Once::new();
/// The full-screen UI owns the terminal: anything else writing to it (a
/// child's stderr, a warning) would draw over the frame.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Something wrote over the frame (a panic message from another thread):
/// the next frame repaints everything.
static DAMAGED: AtomicBool = AtomicBool::new(false);

/// Whether the full-screen UI is running. Code that would print to the
/// terminal (stderr warnings, inherited child stderr) checks this first.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Where a child process's stderr should go: nowhere while the UI is up.
pub fn child_stderr() -> std::process::Stdio {
    if active() {
        std::process::Stdio::null()
    } else {
        std::process::Stdio::inherit()
    }
}

/// Put the terminal back the way the shell found it. Safe to call twice.
fn restore_terminal() {
    let mut out = io::stdout();
    // One at a time: a batch stops at its first failure, and the legacy
    // Windows console rejects bracketed paste, which must not keep the
    // alternate screen up.
    let _ = execute!(out, DisableMouseCapture);
    let _ = execute!(out, DisableBracketedPaste);
    let _ = execute!(out, EnableLineWrap, cursor::Show);
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

/// The terminal's size in cells. A pty nobody sized (`script` fed by a
/// pipe, some CI runners) reports 0×0, meaning unknown: assume 80×24.
pub fn terminal_size() -> (u16, u16) {
    match terminal::size() {
        Ok((width, height)) if width > 0 && height > 0 => (width, height),
        _ => (80, 24),
    }
}

/// The terminal while the full-screen UI runs.
pub struct Screen {
    previous: Vec<String>,
    width: u16,
    height: u16,
    mouse: bool,
    title: String,
    active: bool,
}

impl Screen {
    /// Take over the terminal: raw mode, alternate screen, hidden cursor,
    /// no auto-wrap, bracketed paste and (optionally) mouse reporting. A panic
    /// hook restores it, so a crash never leaves the shell unusable.
    pub fn enter(mouse: bool) -> io::Result<Self> {
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // The UI runs on the main thread: a panic there ends it, so
                // hand the terminal back first. A panicking worker task is
                // caught by tokio and the UI keeps going: just repaint over
                // the message.
                if std::thread::current().name() == Some("main") {
                    restore_terminal();
                } else if active() {
                    DAMAGED.store(true, Ordering::Relaxed);
                }
                previous(info);
            }));
        });
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, cursor::Hide, DisableLineWrap)?;
        // Optional: the legacy Windows console has no bracketed paste, and
        // pasting still works without it (just not as one event).
        let _ = execute!(out, EnableBracketedPaste);
        if mouse {
            execute!(out, EnableMouseCapture)?;
        }
        let (width, height) = terminal_size();
        ACTIVE.store(true, Ordering::Relaxed);
        Ok(Self {
            previous: Vec::new(),
            width,
            height,
            mouse,
            title: String::new(),
            active: true,
        })
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// Re-read the size after a resize event; the next frame repaints fully.
    pub fn resized(&mut self, width: u16, height: u16) {
        let (width, height) = if width == 0 || height == 0 {
            terminal_size()
        } else {
            (width, height)
        };
        self.width = width;
        self.height = height;
        self.previous.clear();
        let _ = io::stdout().write_all(b"\x1b[2J");
    }

    /// Forget what is on screen so the next frame repaints every row.
    pub fn invalidate(&mut self) {
        self.previous.clear();
    }

    pub fn mouse(&self) -> bool {
        self.mouse
    }

    /// Turn mouse reporting on or off at runtime (the settings toggle).
    pub fn set_mouse(&mut self, on: bool) {
        if on == self.mouse || !self.active {
            return;
        }
        let mut out = io::stdout();
        let _ = if on {
            execute!(out, EnableMouseCapture)
        } else {
            execute!(out, DisableMouseCapture)
        };
        self.mouse = on;
    }

    /// Set the terminal title (OSC 0), skipping the write when unchanged.
    pub fn set_title(&mut self, title: &str) {
        if title == self.title {
            return;
        }
        self.title = title.to_string();
        // Strip control characters so a track title can't inject escapes.
        let clean: String = title.chars().filter(|c| !c.is_control()).collect();
        let mut out = io::stdout();
        let _ = write!(out, "\x1b]0;{clean}\x07");
        let _ = out.flush();
    }

    /// Draw a frame: `rows` are already fitted to the width. Only changed rows
    /// are written, all in one synchronized update.
    pub fn present(&mut self, rows: &[String]) -> io::Result<()> {
        if DAMAGED.swap(false, Ordering::Relaxed) {
            self.previous.clear();
            io::stdout().write_all(b"\x1b[2J")?;
        }
        if self.previous.len() != rows.len() {
            self.previous = vec![String::from("\u{0}"); rows.len()];
        }
        let mut buf = String::new();
        for (index, row) in rows.iter().enumerate() {
            if self.previous[index] != *row {
                let _ = write!(buf, "\x1b[{};1H{row}", index + 1);
            }
        }
        if buf.is_empty() {
            return Ok(());
        }
        let mut out = io::stdout();
        out.write_all(b"\x1b[?2026h")?;
        out.write_all(buf.as_bytes())?;
        out.write_all(b"\x1b[?2026l")?;
        out.flush()?;
        self.previous.clear();
        self.previous.extend(rows.iter().cloned());
        Ok(())
    }

    /// Give the terminal back (also done on drop).
    pub fn leave(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        ACTIVE.store(false, Ordering::Relaxed);
        restore_terminal();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Read terminal events on a dedicated thread and hand them to the async
/// UI loop. The thread ends when the receiver is dropped.
pub fn spawn_events() -> tokio::sync::mpsc::UnboundedReceiver<Event> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = std::thread::Builder::new()
        .name("scl-input".into())
        .spawn(move || {
            loop {
                // Poll with a timeout so a closed receiver is noticed even
                // when no key is ever pressed again.
                match crossterm::event::poll(std::time::Duration::from_millis(250)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(event) => {
                            if tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                    },
                    Ok(false) => {
                        if tx.is_closed() {
                            break;
                        }
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_are_plain_text_outside_a_scope() {
        assert_eq!(hit(3, "row"), "row");
        let _scope = HitScope::enable();
        assert!(hit(3, "row").contains("scl:3"));
    }

    #[test]
    fn scopes_nest_and_restore() {
        assert!(!hits_enabled());
        {
            let _outer = HitScope::enable();
            {
                let _inner = HitScope::enable();
                assert!(hits_enabled());
            }
            assert!(hits_enabled());
        }
        assert!(!hits_enabled());
    }

    #[test]
    fn layout_records_spans_and_pads_to_width() {
        let _scope = HitScope::enable();
        let line = format!("ab{}ef", hit(7, "\x1b[1mcd\x1b[0m"));
        let (row, spans) = layout(&line, 10, None);
        assert_eq!(
            spans,
            vec![Span {
                start: 2,
                end: 4,
                id: 7,
                kind: SpanKind::Row,
            }]
        );
        assert_eq!(visible_width(&row), 10);
        assert!(!row.contains("scl:"), "markers are stripped: {row:?}");
        assert!(row.contains("\x1b[1m"), "SGR is kept");
    }

    #[test]
    fn layout_cuts_wide_chars_at_the_edge() {
        let (row, _) = layout("日本語", 5, None);
        // Two double-width chars fit in 5 columns; the third would overflow,
        // so it is dropped and one space pads the row.
        assert_eq!(visible_width(&row), 5);
        assert!(row.starts_with("日本"));
        assert!(!row.contains('語'));
    }

    #[test]
    fn layout_drops_cursor_movement_but_keeps_colors() {
        let (row, _) = layout("\x1b[2K\x1b[31mred\x1b[0m\x1b7\x1b8", 4, None);
        assert!(!row.contains("\x1b[2K"));
        assert!(!row.contains("\x1b7"));
        assert!(row.contains("\x1b[31mred"));
    }

    #[test]
    fn span_is_clipped_to_the_visible_width() {
        let _scope = HitScope::enable();
        let (_, spans) = layout(&hit(1, "abcdefgh"), 4, None);
        assert_eq!(spans[0].end, 4);
    }

    #[test]
    fn highlight_survives_inner_resets() {
        let h = Highlight {
            start: 0,
            end: 3,
            on: "<on>",
            off: "<off>",
        };
        let (row, _) = layout("a\x1b[0mbc", 5, Some(&h));
        assert!(row.starts_with("<on>a\x1b[0m<on>bc<off>"), "{row:?}");
    }

    #[test]
    fn cells_map_columns_to_visible_characters() {
        let line = format!("\x1b[2m│\x1b[0m {} 世", hit(1, "ab"));
        assert_eq!(cells(&line), ['│', ' ', 'a', 'b', ' ', '世', '\0']);
    }

    #[test]
    fn text_after_a_highlight_gets_its_own_color_back() {
        let h = Highlight {
            start: 0,
            end: 2,
            on: "<on>",
            off: "<off>",
        };
        // A dim border right after the highlighted text keeps its color.
        let (row, _) = layout("ab\x1b[2m\x1b[31m│", 4, Some(&h));
        assert!(
            row.starts_with("<on>ab\x1b[2m<on>\x1b[31m<on><off>\x1b[2m\x1b[31m│"),
            "{row:?}"
        );
        // After a reset there is nothing to restore.
        let (row, _) = layout("ab\x1b[0mc", 4, Some(&h));
        assert!(row.starts_with("<on>ab\x1b[0m<on><off>c"), "{row:?}");
    }

    #[test]
    fn button_spans_are_tagged_as_buttons() {
        let _scope = HitScope::enable();
        let line = format!("{} {} {}", hit(1, "row"), button(2, "⏮"), button(3, "⏯"));
        let (_, spans) = layout(&line, 20, None);
        assert_eq!(
            spans.iter().map(|s| (s.id, s.kind)).collect::<Vec<_>>(),
            vec![
                (1, SpanKind::Row),
                (2, SpanKind::Button),
                (3, SpanKind::Button)
            ]
        );
    }

    #[test]
    fn strip_hits_removes_markers_only() {
        let _scope = HitScope::enable();
        let text = format!("x{}y", hit(2, "\x1b[1mz\x1b[0m"));
        assert_eq!(strip_hits(&text), "x\x1b[1mz\x1b[0my");
    }

    #[test]
    fn hit_line_keeps_the_newline_outside() {
        let _scope = HitScope::enable();
        let line = hit_line(4, "row\n");
        assert!(line.ends_with(&format!("{HIT_CLOSE}\n")));
    }

    #[test]
    fn emoji_presentation_counts_two_columns() {
        assert_eq!(visible_width("👁️"), 2);
        assert_eq!(visible_width("✷ likes"), 7);
    }
}
