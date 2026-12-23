//! ANSI styling for the CLI. SoundCloud orange (#FF5500) by default,
//! overridable from `~/.config/soundclied/config.toml` (`[theme] accent`).

/// SoundCloud brand orange.
pub const SOUNDCLOUD_ORANGE: Rgb = Rgb::new(255, 85, 0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn fg(self) -> String {
        format!("\x1b[38;2;{};{};{}m", self.r, self.g, self.b)
    }

    /// Scale brightness by `f` (0.0 = black, 1.0 = unchanged, >1 brightens).
    pub fn scale(self, f: f64) -> Self {
        let ch = |v: u8| (v as f64 * f).round().clamp(0.0, 255.0) as u8;
        Self::new(ch(self.r), ch(self.g), ch(self.b))
    }

    /// Linear blend toward `other` by `t` (0.0 = self, 1.0 = other).
    pub fn lerp(self, other: Self, t: f64) -> Self {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| (a as f64 + (b as f64 - a as f64) * t).round() as u8;
        Self::new(
            mix(self.r, other.r),
            mix(self.g, other.g),
            mix(self.b, other.b),
        )
    }
}

/// A named, built-in color scheme. `blurb` is a short human description shown
/// by the `theme` command.
#[derive(Debug, Clone, Copy)]
pub struct Preset {
    pub name: &'static str,
    pub blurb: &'static str,
    pub accent: Rgb,
    pub muted: Rgb,
    pub error: Rgb,
    pub ok: Rgb,
    pub dim: Rgb,
}

/// The built-in themes. The first entry is the default. Palettes are tuned
/// approximations of the popular schemes, kept readable on dark terminals.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "soundcloud",
        blurb: "the default brand orange",
        accent: SOUNDCLOUD_ORANGE,
        muted: Rgb::new(150, 150, 150),
        error: Rgb::new(255, 100, 100),
        ok: Rgb::new(120, 200, 120),
        dim: Rgb::new(90, 90, 90),
    },
    Preset {
        name: "dracula",
        blurb: "purple on dark",
        accent: Rgb::new(0xBD, 0x93, 0xF9),
        muted: Rgb::new(0x62, 0x72, 0xA4),
        error: Rgb::new(0xFF, 0x55, 0x55),
        ok: Rgb::new(0x50, 0xFA, 0x7B),
        dim: Rgb::new(0x44, 0x47, 0x5A),
    },
    Preset {
        name: "nord",
        blurb: "arctic frost blue",
        accent: Rgb::new(0x88, 0xC0, 0xD0),
        muted: Rgb::new(0x81, 0xA1, 0xC1),
        error: Rgb::new(0xBF, 0x61, 0x6A),
        ok: Rgb::new(0xA3, 0xBE, 0x8C),
        dim: Rgb::new(0x4C, 0x56, 0x6A),
    },
    Preset {
        name: "gruvbox",
        blurb: "retro warm yellow",
        accent: Rgb::new(0xFA, 0xBD, 0x2F),
        muted: Rgb::new(0xA8, 0x99, 0x84),
        error: Rgb::new(0xFB, 0x49, 0x34),
        ok: Rgb::new(0xB8, 0xBB, 0x26),
        dim: Rgb::new(0x66, 0x5C, 0x54),
    },
    Preset {
        name: "monokai",
        blurb: "classic editor cyan",
        accent: Rgb::new(0x66, 0xD9, 0xEF),
        muted: Rgb::new(0xA6, 0xA6, 0x90),
        error: Rgb::new(0xF9, 0x26, 0x72),
        ok: Rgb::new(0xA6, 0xE2, 0x2E),
        dim: Rgb::new(0x75, 0x71, 0x5E),
    },
    Preset {
        name: "solarized",
        blurb: "precision blue",
        accent: Rgb::new(0x26, 0x8B, 0xD2),
        muted: Rgb::new(0x83, 0x94, 0x96),
        error: Rgb::new(0xDC, 0x32, 0x2F),
        ok: Rgb::new(0x85, 0x99, 0x00),
        dim: Rgb::new(0x58, 0x6E, 0x75),
    },
    Preset {
        name: "matrix",
        blurb: "terminal green",
        accent: Rgb::new(0x00, 0xFF, 0x41),
        muted: Rgb::new(0x00, 0xB3, 0x3C),
        error: Rgb::new(0xFF, 0x31, 0x31),
        ok: Rgb::new(0x00, 0xFF, 0x41),
        dim: Rgb::new(0x00, 0x7A, 0x29),
    },
    Preset {
        name: "mono",
        blurb: "grayscale, glyph-driven",
        accent: Rgb::new(0xF0, 0xF0, 0xF0),
        muted: Rgb::new(0xA0, 0xA0, 0xA0),
        error: Rgb::new(0xDC, 0xDC, 0xDC),
        ok: Rgb::new(0xC8, 0xC8, 0xC8),
        dim: Rgb::new(0x64, 0x64, 0x64),
    },
];

/// Palette + whether ANSI output is enabled. `name` tracks the active preset
/// so the `theme` command can mark it; an accent override keeps the preset name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub accent: Rgb,
    pub muted: Rgb,
    pub error: Rgb,
    pub ok: Rgb,
    pub dim: Rgb,
    pub enabled: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_preset(&PRESETS[0])
    }
}

impl Theme {
    fn from_preset(preset: &Preset) -> Self {
        Self {
            name: preset.name,
            accent: preset.accent,
            muted: preset.muted,
            error: preset.error,
            ok: preset.ok,
            dim: preset.dim,
            enabled: true,
        }
    }

    /// Look up a built-in theme by name (case-insensitive). `None` if unknown.
    pub fn named(name: &str) -> Option<Self> {
        let name = name.trim().to_lowercase();
        PRESETS
            .iter()
            .find(|preset| preset.name == name)
            .map(Self::from_preset)
    }

    /// Resolve a preset name plus an optional accent override into a theme.
    /// An unknown name falls back to the default; an invalid accent keeps the
    /// preset's accent. `NO_COLOR` disables ANSI output.
    pub fn resolve(name: Option<&str>, accent: Option<&str>) -> Self {
        let mut theme = name.and_then(Self::named).unwrap_or_default();
        if let Some(accent) = accent
            && let Some(color) = parse_hex_color(accent)
        {
            theme.accent = color;
        }
        theme.enabled = std::env::var_os("NO_COLOR").is_none();
        theme
    }

    /// Build a theme with an accent override (invalid values fall back to
    /// SoundCloud orange). `NO_COLOR` disables ANSI output.
    pub fn with_accent(accent: Option<&str>) -> Self {
        Self::resolve(None, accent)
    }

    /// Disable styling (piped output, `--no-color`, dumb terminals).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled && std::env::var_os("NO_COLOR").is_none();
    }

    pub fn paint(&self, text: &str, color: Rgb) -> String {
        if !self.enabled || text.is_empty() {
            return text.to_string();
        }
        format!("{}{}\x1b[0m", color.fg(), text)
    }

    pub fn accent(&self, text: &str) -> String {
        self.paint(text, self.accent)
    }

    pub fn muted(&self, text: &str) -> String {
        self.paint(text, self.muted)
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint(text, self.dim)
    }

    pub fn error(&self, text: &str) -> String {
        self.paint(text, self.error)
    }

    pub fn ok(&self, text: &str) -> String {
        self.paint(text, self.ok)
    }

    pub fn bold(&self, text: &str) -> String {
        if !self.enabled || text.is_empty() {
            return text.to_string();
        }
        format!("\x1b[1m{text}\x1b[0m")
    }

    pub fn accent_bold(&self, text: &str) -> String {
        if !self.enabled || text.is_empty() {
            return text.to_string();
        }
        format!("\x1b[1m{}{}\x1b[0m", self.accent.fg(), text)
    }

    /// Render `text` with a bright glint sweeping across the letters — the
    /// shimmering status-text effect. `tick` advances the glint; callers bump
    /// it once per animation frame. Plain text when color is disabled.
    pub fn shimmer(&self, text: &str, tick: u64) -> String {
        if !self.enabled || text.is_empty() {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let span = chars.len() as f64 + 8.0;
        let pos = (tick as f64) % span - 4.0;
        let base = self.accent.scale(0.5);
        let hot = self.accent.lerp(Rgb::new(255, 255, 255), 0.45);
        let mut out = String::new();
        for (i, c) in chars.iter().enumerate() {
            let d = i as f64 - pos;
            let glow = (-(d * d) / (2.0 * 1.6 * 1.6)).exp();
            let color = base.lerp(hot, glow);
            out.push_str(&format!(
                "\x1b[38;2;{};{};{}m{}",
                color.r, color.g, color.b, c
            ));
        }
        out.push_str("\x1b[0m");
        out
    }
}

/// Parse `#RRGGBB`, `RRGGBB`, `#RGB` or `RGB`.
pub fn parse_hex_color(input: &str) -> Option<Rgb> {
    let hex = input.trim().trim_start_matches('#');
    let expanded = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 => hex.to_string(),
        _ => return None,
    };
    let value = u32::from_str_radix(&expanded, 16).ok()?;
    Some(Rgb::new(
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
    ))
}

/// Repaint already-styled `text` for a theme switch: every truecolor
/// foreground that is one of `from`'s palette roles becomes `to`'s color for
/// that role. Other colors (cover art, gradients) are left alone.
pub fn recolor(text: &str, from: &Theme, to: &Theme) -> String {
    const PREFIX: &str = "\x1b[38;2;";
    let pairs = [
        (from.accent, to.accent),
        (from.muted, to.muted),
        (from.dim, to.dim),
        (from.ok, to.ok),
        (from.error, to.error),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        out.push_str(&rest[..at]);
        let after = &rest[at + PREFIX.len()..];
        let Some(end) = after.find('m') else {
            out.push_str(&rest[at..]);
            return out;
        };
        let mut parts = after[..end].split(';').map(|part| part.parse::<u8>().ok());
        let parsed = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(Some(r)), Some(Some(g)), Some(Some(b)), None) => Some(Rgb::new(r, g, b)),
            _ => None,
        };
        match parsed {
            Some(color) => {
                let mapped = pairs
                    .iter()
                    .find(|(old, _)| *old == color)
                    .map_or(color, |(_, new)| *new);
                out.push_str(&mapped.fg());
            }
            None => out.push_str(&rest[at..at + PREFIX.len() + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recolor_maps_palette_roles_and_keeps_other_colors() {
        let from = Theme::named("soundcloud").unwrap();
        let to = Theme::named("dracula").unwrap();
        let other = Rgb::new(1, 2, 3);
        let text = format!(
            "{} {} {}",
            from.accent("a"),
            from.dim("d"),
            from.paint("x", other)
        );
        let out = recolor(&text, &from, &to);
        assert_eq!(
            out,
            format!(
                "{} {} {}",
                to.accent("a"),
                to.dim("d"),
                to.paint("x", other)
            )
        );
        // Plain text and unrelated escapes pass through.
        assert_eq!(
            recolor("plain \x1b[1mbold\x1b[0m", &from, &to),
            "plain \x1b[1mbold\x1b[0m"
        );
    }

    #[test]
    fn default_accent_is_soundcloud_orange() {
        assert_eq!(Theme::default().accent, Rgb::new(255, 85, 0));
        assert_eq!(SOUNDCLOUD_ORANGE, Rgb::new(255, 85, 0));
    }

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_hex_color("#FF5500"), Some(Rgb::new(255, 85, 0)));
        assert_eq!(parse_hex_color("ff5500"), Some(Rgb::new(255, 85, 0)));
        assert_eq!(parse_hex_color("#f50"), Some(Rgb::new(255, 85, 0)));
        assert_eq!(parse_hex_color(" nope "), None);
        assert_eq!(parse_hex_color("#12345"), None);
    }

    #[test]
    fn accent_override_and_fallback() {
        assert_eq!(
            Theme::with_accent(Some("#00FF00")).accent,
            Rgb::new(0, 255, 0)
        );
        assert_eq!(
            Theme::with_accent(Some("garbage")).accent,
            SOUNDCLOUD_ORANGE
        );
        assert_eq!(Theme::with_accent(None).accent, SOUNDCLOUD_ORANGE);
    }

    #[test]
    fn disabled_theme_emits_plain_text() {
        let mut theme = Theme::default();
        theme.set_enabled(false);
        assert_eq!(theme.accent("hello"), "hello");
        assert_eq!(theme.bold("hello"), "hello");
        assert_eq!(theme.error("boom"), "boom");
    }

    #[test]
    fn enabled_theme_uses_truecolor() {
        let theme = Theme::default();
        assert!(theme.accent("x").contains("38;2;255;85;0"));
        assert!(theme.bold("x").contains("\x1b[1m"));
    }

    #[test]
    fn default_is_the_soundcloud_preset() {
        let theme = Theme::default();
        assert_eq!(theme.name, "soundcloud");
        assert_eq!(theme.accent, SOUNDCLOUD_ORANGE);
    }

    #[test]
    fn named_resolves_every_preset_case_insensitively() {
        for preset in PRESETS {
            let theme = Theme::named(preset.name).expect("preset must resolve");
            assert_eq!(theme.name, preset.name);
            assert_eq!(theme.accent, preset.accent);
            assert_eq!(
                Theme::named(&preset.name.to_uppercase()).unwrap().name,
                preset.name
            );
        }
        assert!(Theme::named("no-such-theme").is_none());
        assert!(Theme::named("").is_none());
    }

    #[test]
    fn presets_are_distinct() {
        assert!(PRESETS.len() >= 2);
        let mut accents: Vec<Rgb> = PRESETS.iter().map(|p| p.accent).collect();
        accents.sort_by_key(|c| (c.r, c.g, c.b));
        accents.dedup();
        assert_eq!(
            accents.len(),
            PRESETS.len(),
            "each theme has a unique accent"
        );
    }

    #[test]
    fn resolve_applies_accent_over_a_preset() {
        let theme = Theme::resolve(Some("nord"), Some("#FF0000"));
        assert_eq!(theme.name, "nord");
        assert_eq!(theme.accent, Rgb::new(255, 0, 0));
        // The rest of the palette stays the preset's.
        assert_eq!(theme.ok, Theme::named("nord").unwrap().ok);
    }

    #[test]
    fn resolve_falls_back_on_unknown_name_or_bad_accent() {
        let unknown = Theme::resolve(Some("bogus"), None);
        assert_eq!(unknown.name, "soundcloud");
        let bad_accent = Theme::resolve(Some("nord"), Some("not-a-color"));
        assert_eq!(bad_accent.accent, Theme::named("nord").unwrap().accent);
    }

    #[test]
    fn rgb_scale_and_lerp() {
        let c = Rgb::new(200, 100, 50);
        assert_eq!(c.scale(0.5), Rgb::new(100, 50, 25));
        assert_eq!(c.scale(1.0), c);
        assert_eq!(c.lerp(Rgb::new(0, 0, 0), 0.0), c);
        assert_eq!(c.lerp(Rgb::new(0, 0, 0), 1.0), Rgb::new(0, 0, 0));
        assert_eq!(c.lerp(Rgb::new(0, 0, 0), 0.5), Rgb::new(100, 50, 25));
    }

    #[test]
    fn shimmer_emits_truecolor_and_keeps_text() {
        let theme = Theme::default();
        let out = theme.shimmer("your likes", 3);
        assert!(out.contains("\x1b[38;2;"), "truecolor per char");
        assert!(out.ends_with("\x1b[0m"), "reset at end");
        // Stripping the ANSI leaves exactly the original text.
        let re = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
        assert_eq!(re.replace_all(&out, ""), "your likes");
    }

    #[test]
    fn shimmer_advances_with_tick_and_is_plain_when_disabled() {
        let theme = Theme::default();
        assert_ne!(theme.shimmer("search", 0), theme.shimmer("search", 5));
        let mut off = Theme::default();
        off.set_enabled(false);
        assert_eq!(off.shimmer("search", 3), "search");
        assert_eq!(theme.shimmer("", 3), "");
    }
}
