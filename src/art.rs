//! Album-art rendering for the terminal.
//!
//! Covers are fetched from SoundCloud's CDN, decoded, downsampled and drawn
//! as full-color half-block characters (two pixels per cell) so they read like
//! the actual photo in any truecolor terminal. When color is disabled the art
//! falls back to a plain ASCII luminance ramp. The renderers are pure so they
//! are unit-testable without a network or a terminal.

use color_eyre::eyre::{Result, eyre};
use image::{DynamicImage, GenericImageView, imageops::FilterType};

/// A rendered cover: one string per row, each `cols` display columns wide.
#[derive(Debug, Clone)]
pub struct RenderedCover {
    pub lines: Vec<String>,
    pub cols: usize,
    pub rows: usize,
}

/// Fetch the raw bytes of an image (cover or avatar) over HTTPS.
pub async fn fetch_bytes(url: &str) -> Result<Vec<u8>> {
    let response = reqwest::Client::new()
        .get(url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(eyre!("cover request returned HTTP {}", response.status()));
    }
    Ok(response.bytes().await?.to_vec())
}

/// Decode image bytes (JPEG/PNG) into a raster.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    image::load_from_memory(bytes).map_err(|e| eyre!("could not decode cover: {e}"))
}

/// Render a cover at `cols` × `rows` cells. With `color`, uses truecolor
/// half-blocks (a `cols` × `2*rows` pixel grid); otherwise an ASCII ramp.
pub fn render(img: &DynamicImage, cols: usize, rows: usize, color: bool) -> RenderedCover {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let lines = if color {
        half_blocks(img, cols, rows)
    } else {
        ascii(img, cols, rows)
    };
    RenderedCover { lines, cols, rows }
}

/// Full-color half-block rendering: each cell shows a top pixel (foreground)
/// and a bottom pixel (background) using ▀.
fn half_blocks(img: &DynamicImage, cols: usize, rows: usize) -> Vec<String> {
    let resized = img.resize_exact(cols as u32, (rows * 2) as u32, FilterType::Lanczos3);
    let rgb = resized.to_rgb8();
    let mut lines = Vec::with_capacity(rows);
    for y in 0..rows {
        let mut line = String::new();
        for x in 0..cols {
            let top = rgb.get_pixel(x as u32, (y * 2) as u32).0;
            let bottom = rgb.get_pixel(x as u32, (y * 2 + 1) as u32).0;
            line.push_str(&format!(
                "\x1b[38;2;{};{};{}m\x1b[48;2;{};{};{}m▀",
                top[0], top[1], top[2], bottom[0], bottom[1], bottom[2]
            ));
        }
        line.push_str("\x1b[0m");
        lines.push(line);
    }
    lines
}

/// Plain ASCII luminance ramp for colorless terminals.
fn ascii(img: &DynamicImage, cols: usize, rows: usize) -> Vec<String> {
    const RAMP: &[u8] = b" .:-=+*#%@";
    let resized = img.resize_exact(cols as u32, rows as u32, FilterType::Lanczos3);
    let luma = resized.to_luma8();
    let mut lines = Vec::with_capacity(rows);
    for y in 0..rows {
        let mut line = String::new();
        for x in 0..cols {
            let value = luma.get_pixel(x as u32, y as u32).0[0] as usize;
            line.push(RAMP[value * RAMP.len() / 256] as char);
        }
        lines.push(line);
    }
    lines
}

/// Choose a cover size (in cells) that fits the terminal width. Covers are
/// square, and terminal cells are ~2:1, so rows ≈ cols / 2.
pub fn cover_size(term_width: usize, max_cols: usize) -> (usize, usize) {
    let cols = max_cols.min(term_width.saturating_sub(4)).max(8);
    let rows = (cols / 2).max(4);
    (cols, rows)
}

/// Size (cols, rows) that preserves the image's aspect ratio inside a
/// `max_cols × max_rows` cell box. Terminal cells are ~2:1 (taller than wide),
/// so a square image needs rows ≈ cols / 2. This keeps banners from being
/// squished into a few noisy rows and avatars from being unreadable specks.
pub fn fit_size(img: &DynamicImage, max_cols: usize, max_rows: usize) -> (usize, usize) {
    let (w, h) = img.dimensions();
    let max_cols = max_cols.max(1);
    let max_rows = max_rows.max(1);
    if w == 0 || h == 0 {
        return (max_cols, max_rows);
    }
    let aspect = w as f64 / h as f64; // physical width / height
    // In cells: cols / (rows * 2) == aspect.
    let rows_at_max_cols = (max_cols as f64 / (2.0 * aspect)).round() as usize;
    if rows_at_max_cols <= max_rows {
        (max_cols, rows_at_max_cols.max(1))
    } else {
        let cols = (max_rows as f64 * 2.0 * aspect).round() as usize;
        (cols.min(max_cols).max(1), max_rows)
    }
}

/// One character cell of composited ASCII art.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cell {
    /// The glyph; `'\0'` marks the right half of a wide character.
    pub ch: char,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub bold: bool,
}

impl Cell {
    const BLANK: Cell = Cell {
        ch: ' ',
        fg: None,
        bg: None,
        bold: false,
    };
}

/// Foreground, background, bold: what an SGR run shares.
type CellStyle = (Option<[u8; 3]>, Option<[u8; 3]>, bool);

/// How [`Canvas::image`] paints a picture into its area.
#[derive(Debug, Clone, Copy)]
pub struct Paint {
    /// Crop to fill the area (keeps the aspect); `false` stretches.
    pub crop: bool,
    /// Only cells inside the inscribed ellipse: a round avatar.
    pub round: bool,
    /// Brightness factor, below 1 for a backdrop that text sits on.
    pub shade: f32,
    /// Never print a blank glyph, so dark parts keep their shape.
    pub solid: bool,
}

impl Default for Paint {
    fn default() -> Self {
        Self {
            crop: true,
            round: false,
            shade: 1.0,
            solid: false,
        }
    }
}

/// A grid of cells to composite (a banner, a round avatar over it, labels)
/// before printing it as ASCII art, colored or plain.
#[derive(Debug, Clone)]
pub struct Canvas {
    pub cols: usize,
    pub rows: usize,
    cells: Vec<Cell>,
}

const CANVAS_RAMP: &[char] = &[' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            cells: vec![Cell::BLANK; cols * rows],
        }
    }

    pub fn cell(&self, x: usize, y: usize) -> Option<&Cell> {
        (x < self.cols && y < self.rows).then(|| &self.cells[y * self.cols + x])
    }

    fn put(&mut self, x: usize, y: usize, cell: Cell) {
        if x < self.cols && y < self.rows {
            self.cells[y * self.cols + x] = cell;
        }
    }

    /// Paint `img` into the `w`×`h` area at (`x`, `y`). Each cell is one
    /// sample; a cell is about twice as tall as wide, which the crop accounts
    /// for. The glyph follows the brightness, the color the pixel.
    pub fn image(
        &mut self,
        img: &DynamicImage,
        (x, y, w, h): (usize, usize, usize, usize),
        paint: Paint,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        let source = if paint.crop {
            crop_to_aspect(img, w as f64 / (h as f64 * 2.0))
        } else {
            img.clone()
        };
        let sampled = source
            .resize_exact(w as u32, h as u32, FilterType::Triangle)
            .to_rgb8();
        for row in 0..h {
            for col in 0..w {
                if paint.round {
                    let dx = (col as f64 + 0.5) / w as f64 * 2.0 - 1.0;
                    let dy = (row as f64 + 0.5) / h as f64 * 2.0 - 1.0;
                    if dx * dx + dy * dy > 1.0 {
                        continue;
                    }
                }
                let [r, g, b] = sampled.get_pixel(col as u32, row as u32).0;
                let shade = |v: u8| (f32::from(v) * paint.shade).clamp(0.0, 255.0) as u8;
                let rgb = [shade(r), shade(g), shade(b)];
                let luma = 0.2126 * f32::from(rgb[0])
                    + 0.7152 * f32::from(rgb[1])
                    + 0.0722 * f32::from(rgb[2]);
                // A mild gamma keeps detail in the darks.
                let level = (luma / 255.0).powf(0.8);
                let last = CANVAS_RAMP.len() - 1;
                let mut index = (level * last as f32).round() as usize;
                if paint.solid {
                    index = index.max(1);
                }
                self.put(
                    x + col,
                    y + row,
                    Cell {
                        ch: CANVAS_RAMP[index.min(last)],
                        fg: Some(rgb),
                        bg: None,
                        bold: false,
                    },
                );
            }
        }
    }

    /// Blank the cells inside the ellipse inscribed in the area: the dark
    /// ring that sets a round avatar off from the banner behind it.
    pub fn clear_ellipse(&mut self, (x, y, w, h): (usize, usize, usize, usize)) {
        for row in 0..h {
            for col in 0..w {
                let dx = (col as f64 + 0.5) / w as f64 * 2.0 - 1.0;
                let dy = (row as f64 + 0.5) / h as f64 * 2.0 - 1.0;
                if dx * dx + dy * dy <= 1.0 {
                    self.put(x + col, y + row, Cell::BLANK);
                }
            }
        }
    }

    /// Write `text` at (`x`, `y`) on `bg`, clipped to the canvas. Returns
    /// the columns used. Wide characters take two cells.
    pub fn label(
        &mut self,
        (x, y): (usize, usize),
        text: &str,
        fg: [u8; 3],
        bg: [u8; 3],
        bold: bool,
    ) -> usize {
        let mut col = x;
        for ch in text.chars() {
            let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width == 0 {
                continue;
            }
            if col + width > self.cols {
                break;
            }
            let cell = Cell {
                ch,
                fg: Some(fg),
                bg: Some(bg),
                bold,
            };
            self.put(col, y, cell);
            if width == 2 {
                self.put(col + 1, y, Cell { ch: '\0', ..cell });
            }
            col += width;
        }
        col - x
    }

    /// The rows as printable strings, each `cols` columns wide: truecolor
    /// glyphs when `color`, plain ASCII otherwise.
    pub fn lines(&self, color: bool) -> Vec<String> {
        (0..self.rows)
            .map(|y| {
                let mut line = String::new();
                let mut style: Option<CellStyle> = None;
                for x in 0..self.cols {
                    let cell = self.cells[y * self.cols + x];
                    if cell.ch == '\0' {
                        continue;
                    }
                    if color {
                        let want = (cell.fg, cell.bg, cell.bold);
                        if style != Some(want) {
                            line.push_str("\x1b[0m");
                            if cell.bold {
                                line.push_str("\x1b[1m");
                            }
                            if let Some([r, g, b]) = cell.fg {
                                line.push_str(&format!("\x1b[38;2;{r};{g};{b}m"));
                            }
                            if let Some([r, g, b]) = cell.bg {
                                line.push_str(&format!("\x1b[48;2;{r};{g};{b}m"));
                            }
                            style = Some(want);
                        }
                    }
                    line.push(cell.ch);
                }
                if color {
                    line.push_str("\x1b[0m");
                }
                line
            })
            .collect()
    }
}

/// Center-crop `img` to `aspect` (width / height, in pixels).
fn crop_to_aspect(img: &DynamicImage, aspect: f64) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || aspect <= 0.0 {
        return img.clone();
    }
    let current = w as f64 / h as f64;
    if (current - aspect).abs() < 0.01 {
        return img.clone();
    }
    if current > aspect {
        let new_w = ((h as f64 * aspect).round() as u32).clamp(1, w);
        img.crop_imm((w - new_w) / 2, 0, new_w, h)
    } else {
        let new_h = ((w as f64 / aspect).round() as u32).clamp(1, h);
        img.crop_imm(0, (h - new_h) / 2, w, new_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn gradient(w: u32, h: u32) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, 128]));
            }
        }
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn half_blocks_have_right_shape_and_color() {
        let img = gradient(32, 32);
        let cover = render(&img, 16, 8, true);
        assert_eq!(cover.cols, 16);
        assert_eq!(cover.rows, 8);
        assert_eq!(cover.lines.len(), 8);
        for line in &cover.lines {
            assert_eq!(line.matches('▀').count(), 16, "one block per column");
            assert!(line.contains("\x1b[38;2;"), "truecolor foreground");
            assert!(line.contains("\x1b[48;2;"), "truecolor background");
            assert!(line.ends_with("\x1b[0m"), "reset at end of line");
        }
    }

    #[test]
    fn ascii_fallback_is_plain_and_shaped() {
        let img = gradient(32, 32);
        let cover = render(&img, 16, 8, false);
        assert_eq!(cover.lines.len(), 8);
        for line in &cover.lines {
            assert_eq!(line.chars().count(), 16);
            assert!(!line.contains('\x1b'), "no ANSI when color is off");
        }
    }

    #[test]
    fn cover_size_fits_and_stays_square_ish() {
        let (cols, rows) = cover_size(80, 40);
        assert!(cols <= 40);
        assert_eq!(rows, cols / 2);
        let (small_cols, _) = cover_size(20, 40);
        assert!(small_cols <= 16);
    }

    #[test]
    fn fit_size_preserves_aspect_and_fits_the_box() {
        // Square avatar: rows ≈ cols / 2 (cells are 2:1).
        let square = gradient(100, 100);
        let (cols, rows) = fit_size(&square, 18, 9);
        assert_eq!(cols, 18);
        assert_eq!(rows, 9);
        // Wide banner (4:1): capped by rows, cols shrink to keep the ratio
        // instead of squishing the full width into a few rows.
        let banner = gradient(400, 100);
        let (bcols, brows) = fit_size(&banner, 90, 5);
        assert_eq!(brows, 5);
        assert!(bcols < 90, "banner cols reduced to keep aspect: {bcols}");
        // The physical aspect is preserved: cols / (rows*2) ≈ 4.
        let ratio = bcols as f64 / (brows as f64 * 2.0);
        assert!((ratio - 4.0).abs() < 0.6, "aspect kept: {ratio}");
        // Never exceeds the box.
        let (c, r) = fit_size(&banner, 20, 3);
        assert!(c <= 20 && r <= 3);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode(b"not an image").is_err());
    }

    #[test]
    fn canvas_composites_a_round_avatar_and_a_label_over_a_banner() {
        let white = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, Rgb([255, 255, 255])));
        let mut canvas = Canvas::new(30, 6);
        canvas.image(&white, (0, 0, 30, 6), Paint::default());
        let black = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, Rgb([0, 0, 0])));
        canvas.image(
            &black,
            (1, 1, 8, 4),
            Paint {
                round: true,
                solid: true,
                ..Paint::default()
            },
        );
        // The avatar's corner is outside the circle: the banner shows through.
        assert_eq!(canvas.cell(1, 1).unwrap().ch, '@');
        // Its middle is the (solid) black avatar.
        assert_eq!(canvas.cell(5, 3).unwrap().ch, '.');
        let used = canvas.label((12, 2), " 名前 A ", [255; 3], [0; 3], true);
        assert_eq!(used, 8);
        let plain = canvas.lines(false);
        assert_eq!(plain.len(), 6);
        for line in &plain {
            assert_eq!(
                unicode_width::UnicodeWidthStr::width(line.as_str()),
                30,
                "{line:?}"
            );
        }
        assert!(plain[2].contains(" 名前 A "), "{:?}", plain[2]);
        let colored = canvas.lines(true);
        assert!(colored[2].contains("\x1b[1m"), "bold label");
        assert!(colored[0].ends_with("\x1b[0m"));
    }

    #[test]
    fn crop_keeps_the_target_aspect() {
        let wide = gradient(400, 100);
        let cropped = crop_to_aspect(&wide, 2.0);
        assert_eq!(cropped.dimensions(), (200, 100));
        let tall = gradient(100, 400);
        assert_eq!(crop_to_aspect(&tall, 1.0).dimensions(), (100, 100));
    }
}
