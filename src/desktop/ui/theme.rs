//! Colors and fonts. One dark palette; every view reads from here.

use gpui::{rgb, App, Global, Rgba, SharedString};

pub fn bg() -> Rgba {
    rgb(0x16181d)
}
pub fn panel() -> Rgba {
    rgb(0x1c1f26)
}
pub fn surface() -> Rgba {
    rgb(0x232731)
}
pub fn surface_hover() -> Rgba {
    rgb(0x2b303c)
}
pub fn selected() -> Rgba {
    rgb(0x2a3550)
}
pub fn border() -> Rgba {
    rgb(0x2e3340)
}
pub fn text() -> Rgba {
    rgb(0xd8dce6)
}
pub fn text_muted() -> Rgba {
    rgb(0x8a91a3)
}
pub fn text_faint() -> Rgba {
    rgb(0x5d6475)
}
pub fn accent() -> Rgba {
    rgb(0x5b8cff)
}
pub fn accent_hover() -> Rgba {
    rgb(0x7aa2ff)
}
pub fn green() -> Rgba {
    rgb(0x4cc38a)
}
pub fn yellow() -> Rgba {
    rgb(0xe5b454)
}
pub fn red() -> Rgba {
    rgb(0xef6461)
}

/// Font families picked from what the system actually has installed; a family
/// name that does not resolve renders nothing useful, so it is checked up front.
pub struct Fonts {
    pub ui: SharedString,
    pub mono: SharedString,
}

impl Global for Fonts {}

const MONO_CANDIDATES: &[&str] = &[
    "JetBrains Mono",
    "JetBrainsMono Nerd Font",
    "SF Mono",
    "Menlo",
    "Cascadia Mono",
    "Consolas",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "Courier New",
];

pub fn init_fonts(cx: &mut App) {
    let text = cx.text_system();
    let available = text.all_font_names();
    let mono = MONO_CANDIDATES
        .iter()
        .find(|c| available.iter().any(|a| a == *c))
        .copied()
        .unwrap_or("monospace");
    // The default UI family is resolved through GPUI's fallback list when it
    // is not installed (on Linux it rarely is), and every lookup of a missing
    // family on that list builds an error again: for each run of text, in
    // every frame. Naming the family it lands on keeps the look and skips
    // the misses.
    let default = gpui::font(".SystemUIFont");
    let ui = text
        .get_font_for_id(text.resolve_font(&default))
        .map_or(default.family, |f| f.family);
    cx.set_global(Fonts {
        ui,
        mono: mono.into(),
    });
}

pub fn ui(cx: &App) -> SharedString {
    cx.global::<Fonts>().ui.clone()
}

pub fn mono(cx: &App) -> SharedString {
    cx.global::<Fonts>().mono.clone()
}
