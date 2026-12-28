//! Delta's "One Dark" look, sampled from a Delta screenshot. Sizes are in logical pixels.

use std::sync::OnceLock;

use gpui::{px, rgb, Hsla, Pixels, SharedString};

static CODE_FAMILY: OnceLock<SharedString> = OnceLock::new();
static CAPTION_FAMILY: OnceLock<SharedString> = OnceLock::new();

/// Picks fonts once at startup, from the fonts installed.
pub fn init_fonts(installed: &[String]) {
    let has = |name: &str| installed.iter().any(|f| f == name);
    let code = if has(code_font()) { code_font() } else { code_font_fallback() };
    let _ = CODE_FAMILY.set(code.into());
    // Windows 11 draws its caption buttons with Segoe Fluent Icons; Windows 10 only has the
    // older Segoe MDL2 Assets, with the same code points.
    let caption = if has("Segoe Fluent Icons") {
        "Segoe Fluent Icons"
    } else {
        "Segoe MDL2 Assets"
    };
    let _ = CAPTION_FAMILY.set(caption.into());
}

pub fn caption_font() -> SharedString {
    CAPTION_FAMILY.get().cloned().unwrap_or_else(|| "Segoe MDL2 Assets".into())
}

pub fn code_family() -> SharedString {
    CODE_FAMILY.get().cloned().unwrap_or_else(|| code_font_fallback().into())
}

pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

// Surfaces
pub const BG: u32 = 0x24272d; // panes, editor, status bar
pub const BAR: u32 = 0x282a30; // tab bars and pane headers
pub const BORDER: u32 = 0x2c2f37;
pub const BORDER_STRONG: u32 = 0x8c94a2;
pub const BORDER_SUBTLE: u32 = 0x3b404b;
pub const ACTIVE_LINE: u32 = 0x292c34;
pub const SELECTED: u32 = 0x3d414b; // selected tree row
pub const HOVER: u32 = 0x30333b;
pub const HOVER_STRONG: u32 = 0x373b44; // hover over an already raised surface (popovers, active toggles)
pub const ELEVATED: u32 = 0x2b2e35; // dialogs, input boxes
pub const CARD: u32 = 0x262930; // subtle cards (user messages, code blocks)
pub const THINKING_BG: u32 = 0x21242b; // model reasoning block surface
pub const INLINE_CODE_BG: u32 = 0x323640; // inline `code` chip
pub const FOCUS_BORDER: u32 = 0x79ace2; // the input that has the keyboard
pub const ADDED_BG: u32 = 0x232e2a; // added lines in diffs
pub const REMOVED_BG: u32 = 0x33272b;
pub const WARNING_BG: u32 = 0x322d22;
pub const ACCENT_BG: u32 = 0x243040; // subtle accent pill/card surface
pub const SELECTION_BG: u32 = 0x30405e; // text selection highlight
pub const MATCH_BG: u32 = 0x4b4228; // find-in-file match
pub const MATCH_ACTIVE_BG: u32 = 0x6f5b28; // current find-in-file match

// Text
pub const TEXT: u32 = 0xc8ccd4;
pub const TEXT_BRIGHT: u32 = 0xdce0e5;
pub const MUTED: u32 = 0xb2b7c3;
pub const DIM: u32 = 0xa9afbb;
pub const LINE_NUMBER: u32 = 0x9096a2;
pub const LINE_NUMBER_ACTIVE: u32 = 0xa1a5ab;

// Accents and syntax
pub const ACCENT: u32 = 0x7eb6f0;
pub const ACCENT_HOVER: u32 = 0x99c7f8;
pub const ACCENT_PRESSED: u32 = 0x679edb;
pub const GREEN: u32 = 0x9bb97b;
pub const RED: u32 = 0xf29797;
pub const RED_HOVER: u32 = 0xffabab;
pub const RED_PRESSED: u32 = 0xda7f7f;
pub const BUTTON_INK: u32 = 0x1b1d22;
pub const YELLOW: u32 = 0xdec184;
pub const PURPLE: u32 = 0xcf9be6;
pub const KEYWORD: u32 = PURPLE;
pub const FUNCTION: u32 = 0x7eb6f1;
pub const TYPE: u32 = 0x7cbdc9;
pub const NUMBER: u32 = 0xd3a676;
pub const STRING: u32 = 0xa1c181;
pub const COMMENT: u32 = 0xa6afbb;
pub const PROPERTY: u32 = ACCENT;

pub const BAR_HEIGHT: Pixels = px(32.);
pub const TITLE_BAR_HEIGHT: Pixels = px(38.);
pub const STATUS_HEIGHT: Pixels = px(28.);
pub const TREE_WIDTH: Pixels = px(252.);
pub const TREE_MIN_WIDTH: Pixels = px(180.);
pub const TREE_MAX_WIDTH: Pixels = px(440.);
pub const TREE_ROW: Pixels = px(24.);
pub const TREE_INDENT: f32 = 14.;

pub const UI_TEXT: Pixels = px(13.);
pub const UI_SMALL: Pixels = px(12.);
pub const PROSE_TEXT: Pixels = px(14.);
pub const CODE_TEXT: Pixels = px(13.5);
pub const CODE_LINE: Pixels = px(21.);
pub const GUTTER: Pixels = px(56.);

/// Delta's code font is a 0.6 em monospace with ligatures; JetBrains Mono matches it.
pub fn code_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "JetBrains Mono"
    } else if cfg!(windows) {
        "Cascadia Mono"
    } else {
        "DejaVu Sans Mono"
    }
}

/// Used when `code_font()` is not installed.
pub fn code_font_fallback() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(windows) {
        "Consolas"
    } else {
        "monospace"
    }
}

pub fn ui_font() -> &'static str {
    if cfg!(windows) {
        "Segoe UI"
    } else {
        ".SystemUIFont"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Rgb = [f64; 3];

    fn channels(hex: u32) -> Rgb {
        let [_, r, g, b] = hex.to_be_bytes();
        [r, g, b].map(|c| f64::from(c) / 255.)
    }

    fn over(fg: u32, bg: Rgb, alpha: f64) -> Rgb {
        let rgb = channels(fg);
        std::array::from_fn(|i| alpha * rgb[i] + (1. - alpha) * bg[i])
    }

    fn luminance(rgb: Rgb) -> f64 {
        let [r, g, b] = rgb.map(|c| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn check(fg: Rgb, bg: Rgb, minimum: f64) {
        let a = luminance(fg);
        let b = luminance(bg);
        let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
        assert!(ratio >= minimum, "{fg:?} / {bg:?} = {ratio}");
    }

    #[test]
    fn informative_text_and_controls_on_dark_surfaces() {
        let surfaces = [BG, BAR, CARD, ELEVATED, THINKING_BG, ACCENT_BG, WARNING_BG];
        let states = [ADDED_BG, REMOVED_BG, HOVER, HOVER_STRONG, SELECTED, INLINE_CODE_BG, SELECTION_BG];
        for bg in surfaces.into_iter().chain(states).map(channels) {
            for fg in [TEXT, TEXT_BRIGHT, MUTED, DIM, ACCENT, RED, GREEN, YELLOW, PURPLE] {
                check(channels(fg), bg, 4.5);
            }
            for fg in [FOCUS_BORDER, BORDER_STRONG, ACCENT_HOVER] {
                check(channels(fg), bg, 3.);
            }
        }
        check(channels(LINE_NUMBER), channels(BG), 4.5);
        check(channels(LINE_NUMBER_ACTIVE), channels(ACTIVE_LINE), 4.5);
        check(channels(ACCENT), channels(BORDER), 3.);
    }

    #[test]
    fn syntax_selection_and_search_results() {
        for bg in [BG, ACTIVE_LINE, CARD, ADDED_BG, REMOVED_BG, SELECTION_BG].map(channels) {
            for fg in [TEXT, KEYWORD, FUNCTION, TYPE, NUMBER, STRING, COMMENT, PROPERTY] {
                check(channels(fg), bg, 4.5);
                check(channels(fg), over(SELECTION_BG, bg, 0.8), 4.5);
            }
        }
        for bg in [MATCH_BG, MATCH_ACTIVE_BG].map(channels) {
            for surface in [bg, over(SELECTION_BG, bg, 0.8)] {
                check(channels(TEXT_BRIGHT), surface, 4.5);
                check(channels(YELLOW), surface, 3.);
                check(channels(ACCENT_HOVER), surface, 3.);
            }
        }
    }

    #[test]
    fn buttons_consent_and_pulse_at_minimum_opacity() {
        for bg in [ACCENT, ACCENT_HOVER, ACCENT_PRESSED, RED, RED_HOVER, RED_PRESSED].map(channels) {
            check(channels(BUTTON_INK), bg, 4.5);
            check(channels(BG), bg, 3.);
            check(channels(HOVER), bg, 3.);
        }
        for surface in [BG, HOVER, WARNING_BG] {
            let bg = over(surface, channels(ELEVATED), 0.92);
            check(over(MUTED, bg, 0.92), bg, 4.5);
            check(over(BORDER_STRONG, bg, 0.92), bg, 3.);
            let checked = over(YELLOW, bg, 0.92);
            check(over(BUTTON_INK, checked, 0.92), checked, 3.);
        }
        for (dot, surface) in [(GREEN, BAR), (YELLOW, WARNING_BG), (ACCENT, ACCENT_BG)] {
            let bg = channels(surface);
            check(over(dot, bg, 0.75), bg, 3.);
        }
    }
}
