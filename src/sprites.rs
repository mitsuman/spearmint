//! Pixel-art icons drawn with rectangles. No emoji or image assets are needed
//! at runtime, which keeps the binary self-contained and the look consistent
//! across macOS, Windows and Linux.

use eframe::egui::{Color32, Painter, Pos2, Rect, Vec2};

use crate::fs::EntryKind;
use crate::theme::Palette;

const LOGO_PATTERN: [&str; 16] = [
    "................",
    ".........#####..",
    ".......#######..",
    ".....#########..",
    "....####+#####..",
    "...####+#####...",
    "..####+#####....",
    "..###+#####.....",
    ".###+#####......",
    ".##+#####.......",
    ".#+#####........",
    "..#####.........",
    "..####..........",
    "...#s...........",
    "...#s...........",
    "....s...........",
];

#[allow(clippy::too_many_arguments)]
fn px_cell(
    painter: &Painter,
    origin: Pos2,
    cell: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: Color32,
) {
    let rect = Rect::from_min_size(
        origin + Vec2::new(x * cell, y * cell),
        Vec2::new(w * cell, h * cell),
    );
    painter.rect_filled(rect, 0.0, color);
}

pub fn draw_logo(painter: &Painter, rect: Rect, p: &Palette) {
    let cell = rect.width() / 16.0;
    for (row, line) in LOGO_PATTERN.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let color = match ch {
                '#' => p.accent,
                '+' => p.text,
                's' => p.accent_soft,
                _ => continue,
            };
            px_cell(
                painter, rect.min, cell, col as f32, row as f32, 1.0, 1.0, color,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    Parent,
    Folder,
    Text,
    Code,
    Image,
    Archive,
    Media,
    Symlink,
    Other,
}

fn glyph_for(name: &str, kind: EntryKind, parent: bool) -> Glyph {
    if parent {
        return Glyph::Parent;
    }
    match kind {
        EntryKind::Directory => Glyph::Folder,
        EntryKind::Symlink => Glyph::Symlink,
        EntryKind::Other => Glyph::Other,
        EntryKind::File => {
            let lower = name.to_lowercase();
            let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
            match ext {
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "svg"
                | "heic" | "avif" | "ico" | "xcf" | "psd" | "tga" | "xpm" | "ppm" | "pgm"
                | "pbm" => Glyph::Image,
                "zip" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "tar" | "lzh" | "lha"
                | "zst" | "zipx" | "dmg" | "iso" | "cab" | "xdf" | "hdm" | "2hd" | "dim" => {
                    Glyph::Archive
                }
                "rs" | "py" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "json" | "toml"
                | "yaml" | "yml" | "html" | "htm" | "css" | "scss" | "c" | "cc" | "cpp" | "cxx"
                | "h" | "hpp" | "sh" | "bash" | "zsh" | "fish" | "bat" | "cmd" | "ps1" | "go"
                | "java" | "kt" | "swift" | "rb" | "php" | "lua" | "pl" | "s" | "asm" | "inc"
                | "makefile" | "cmake" | "sql" | "xml" | "md" | "x" | "r" | "mak" => Glyph::Code,
                "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "mid" | "midi"
                | "mp4" | "mov" | "avi" | "mkv" | "webm" | "m4v" | "flv" | "wmv" | "mpg"
                | "mpeg" => Glyph::Media,
                _ => Glyph::Text,
            }
        }
    }
}

/// Draw a 16x16 pixel icon. `background` is the row's actual fill colour so
/// that cut-outs blend into whichever selection/hover state is current.
#[allow(clippy::too_many_arguments)]
pub fn draw_entry_icon(
    painter: &Painter,
    rect: Rect,
    name: &str,
    kind: EntryKind,
    parent: bool,
    on_cursor: bool,
    background: Color32,
    p: &Palette,
) {
    let cell = rect.width() / 16.0;
    let o = rect.min;
    let r = |x: f32, y: f32, w: f32, h: f32, color: Color32| {
        px_cell(painter, o, cell, x, y, w, h, color);
    };

    let glyph = glyph_for(name, kind, parent);
    let category = match glyph {
        Glyph::Parent | Glyph::Folder => p.folder,
        Glyph::Text => p.file,
        Glyph::Code => p.code,
        Glyph::Image => p.image,
        Glyph::Archive => p.archive,
        Glyph::Media => p.media,
        Glyph::Symlink => p.symlink,
        Glyph::Other => p.other,
    };
    let main = if on_cursor { p.on_accent } else { category };
    let shade = if on_cursor { p.on_accent } else { p.bg_deep };
    let cut = background;

    match glyph {
        Glyph::Parent | Glyph::Folder => {
            // Tab and body, with a one-pixel shadow along the right/bottom.
            r(1.0, 4.0, 5.0, 2.0, main);
            r(2.0, 3.0, 3.0, 1.0, main);
            r(0.0, 6.0, 16.0, 8.0, shade);
            r(1.0, 6.0, 14.0, 7.0, main);
            r(1.0, 6.0, 4.0, 1.0, main);
            if glyph == Glyph::Parent {
                // Up-arrow cut out of the folder body.
                r(7.0, 9.0, 2.0, 3.0, cut);
                r(6.0, 10.0, 4.0, 1.0, cut);
                r(5.0, 11.0, 6.0, 1.0, cut);
            } else {
                // Subtle upper lip.
                r(2.0, 7.0, 11.0, 1.0, shade);
            }
        }
        Glyph::Symlink => {
            // Diagonal arrow pointing up-right.
            r(3.0, 10.0, 7.0, 2.0, main);
            r(9.0, 9.0, 2.0, 1.0, main);
            r(11.0, 8.0, 2.0, 1.0, main);
            r(12.0, 6.0, 2.0, 3.0, main);
            r(10.0, 7.0, 2.0, 1.0, main);
            r(8.0, 8.0, 2.0, 1.0, main);
            r(1.0, 13.0, 5.0, 1.0, shade);
        }
        Glyph::Other => {
            // Page with four cut-out dots (unknown file type).
            r(3.0, 1.0, 10.0, 14.0, shade);
            r(3.0, 1.0, 9.0, 13.0, main);
            r(10.0, 1.0, 2.0, 1.0, cut);
            r(11.0, 2.0, 1.0, 1.0, cut);
            r(5.0, 5.0, 2.0, 2.0, cut);
            r(9.0, 5.0, 2.0, 2.0, cut);
            r(5.0, 9.0, 2.0, 2.0, cut);
            r(9.0, 9.0, 2.0, 2.0, cut);
        }
        _ => {
            // Shared page silhouette with a folded top-right corner.
            r(3.0, 1.0, 10.0, 14.0, shade);
            r(3.0, 1.0, 9.0, 13.0, main);
            r(10.0, 1.0, 2.0, 1.0, cut);
            r(11.0, 2.0, 1.0, 1.0, cut);

            match glyph {
                Glyph::Text => {
                    r(5.0, 5.0, 5.0, 1.0, cut);
                    r(5.0, 7.0, 5.0, 1.0, cut);
                    r(5.0, 9.0, 3.0, 1.0, cut);
                }
                Glyph::Code => {
                    r(5.0, 5.0, 1.0, 1.0, cut);
                    r(4.0, 6.0, 1.0, 2.0, cut);
                    r(5.0, 8.0, 1.0, 1.0, cut);
                    r(9.0, 5.0, 1.0, 1.0, cut);
                    r(10.0, 6.0, 1.0, 2.0, cut);
                    r(9.0, 8.0, 1.0, 1.0, cut);
                    r(7.0, 6.0, 1.0, 1.0, cut);
                    r(6.0, 7.0, 1.0, 1.0, cut);
                    r(7.0, 8.0, 1.0, 1.0, cut);
                }
                Glyph::Image => {
                    let accent = if on_cursor { main } else { p.image };
                    r(4.0, 4.0, 7.0, 7.0, cut);
                    r(5.0, 5.0, 5.0, 5.0, accent);
                    r(6.0, 8.0, 1.0, 1.0, cut);
                    r(7.0, 7.0, 1.0, 2.0, cut);
                    r(8.0, 8.0, 1.0, 1.0, cut);
                    r(8.0, 6.0, 1.0, 1.0, cut);
                }
                Glyph::Archive => {
                    r(6.0, 2.0, 1.0, 11.0, cut);
                    r(8.0, 2.0, 1.0, 11.0, cut);
                    r(5.0, 7.0, 5.0, 1.0, cut);
                }
                Glyph::Media => {
                    r(6.0, 5.0, 1.0, 5.0, cut);
                    r(7.0, 6.0, 1.0, 3.0, cut);
                    r(8.0, 7.0, 1.0, 1.0, cut);
                }
                _ => {
                    r(5.0, 5.0, 5.0, 1.0, cut);
                    r(5.0, 7.0, 5.0, 1.0, cut);
                    r(5.0, 9.0, 3.0, 1.0, cut);
                }
            }
        }
    }
}
