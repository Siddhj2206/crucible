//! Live Triton theme synchronization via `$XDG_STATE_HOME/triton/palette.json`.
//!
//! Crucible does not invent custom app-level theming: like a GTK app following
//! the system GTK theme, it reads Triton's semantic palette export and updates
//! live whenever Triton changes wallpaper or toggles Dark/Light mode.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use triton_design::color::{Color, Scheme, Variant};
use triton_kit::Theme;

/// Default relative path under `$XDG_STATE_HOME` written by Triton.
const TRITON_PALETTE_DIR: &str = "triton";
const TRITON_PALETTE_FILE: &str = "palette.json";

/// Resolve the path to Triton's live `palette.json` (`$XDG_STATE_HOME/triton/palette.json`).
pub fn triton_palette_path() -> Option<PathBuf> {
    if let Ok(state_home) = env::var("XDG_STATE_HOME")
        && !state_home.is_empty()
    {
        return Some(
            PathBuf::from(state_home)
                .join(TRITON_PALETTE_DIR)
                .join(TRITON_PALETTE_FILE),
        );
    }
    env::var("HOME").ok().filter(|h| !h.is_empty()).map(|home| {
        PathBuf::from(home)
            .join(".local/state")
            .join(TRITON_PALETTE_DIR)
            .join(TRITON_PALETTE_FILE)
    })
}

/// Load the active Triton [`Theme`] from `$XDG_STATE_HOME/triton/palette.json`,
/// falling back to [`Theme::dark()`] if Triton is not running or the file is absent.
pub fn load_triton_theme() -> Theme {
    let Some(path) = triton_palette_path() else {
        return Theme::dark();
    };
    load_theme_from_path(&path).unwrap_or_else(Theme::dark)
}

/// Parse a Triton `palette.json` file at `path` into a [`Theme`].
pub fn load_theme_from_path(path: &Path) -> Option<Theme> {
    let raw = fs::read_to_string(path).ok()?;
    parse_triton_palette(&raw)
}

#[derive(Debug, Deserialize)]
struct PaletteFile {
    variant: String,
    scheme: SchemeHex,
}

#[derive(Debug, Deserialize)]
struct SchemeHex {
    primary: String,
    on_primary: String,
    primary_container: String,
    on_primary_container: String,
    secondary: String,
    on_secondary: String,
    secondary_container: String,
    on_secondary_container: String,
    tertiary: String,
    on_tertiary: String,
    tertiary_container: String,
    on_tertiary_container: String,
    error: String,
    on_error: String,
    error_container: String,
    on_error_container: String,
    surface: String,
    surface_container_lowest: String,
    surface_container_low: String,
    surface_container: String,
    surface_container_high: String,
    surface_container_highest: String,
    on_surface: String,
    on_surface_variant: String,
    outline: String,
    outline_variant: String,
    signal_warn: String,
    signal_info: String,
}

/// Parse Triton's `palette.json` content into a [`Theme`].
pub fn parse_triton_palette(json: &str) -> Option<Theme> {
    let parsed: PaletteFile = serde_json::from_str(json).ok()?;
    let variant = match parsed.variant.as_str() {
        "light" => Variant::Light,
        "dark" => Variant::Dark,
        _ => return None,
    };
    let s = &parsed.scheme;
    let scheme = Scheme {
        primary: parse_hex6(&s.primary)?,
        on_primary: parse_hex6(&s.on_primary)?,
        primary_container: parse_hex6(&s.primary_container)?,
        on_primary_container: parse_hex6(&s.on_primary_container)?,
        secondary: parse_hex6(&s.secondary)?,
        on_secondary: parse_hex6(&s.on_secondary)?,
        secondary_container: parse_hex6(&s.secondary_container)?,
        on_secondary_container: parse_hex6(&s.on_secondary_container)?,
        tertiary: parse_hex6(&s.tertiary)?,
        on_tertiary: parse_hex6(&s.on_tertiary)?,
        tertiary_container: parse_hex6(&s.tertiary_container)?,
        on_tertiary_container: parse_hex6(&s.on_tertiary_container)?,
        error: parse_hex6(&s.error)?,
        on_error: parse_hex6(&s.on_error)?,
        error_container: parse_hex6(&s.error_container)?,
        on_error_container: parse_hex6(&s.on_error_container)?,
        surface: parse_hex6(&s.surface)?,
        surface_container_lowest: parse_hex6(&s.surface_container_lowest)?,
        surface_container_low: parse_hex6(&s.surface_container_low)?,
        surface_container: parse_hex6(&s.surface_container)?,
        surface_container_high: parse_hex6(&s.surface_container_high)?,
        surface_container_highest: parse_hex6(&s.surface_container_highest)?,
        on_surface: parse_hex6(&s.on_surface)?,
        on_surface_variant: parse_hex6(&s.on_surface_variant)?,
        outline: parse_hex6(&s.outline)?,
        outline_variant: parse_hex6(&s.outline_variant)?,
        signal_warn: parse_hex6(&s.signal_warn)?,
        signal_info: parse_hex6(&s.signal_info)?,
    };
    Some(Theme { scheme, variant })
}

fn parse_hex6(hex: &str) -> Option<Color> {
    let raw = hex.strip_prefix('#')?;
    if raw.len() != 6 || !raw.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some(Color::from_rgb8(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_palette_json(variant: &str, primary: &str) -> String {
        format!(
            r##"{{
  "variant": "{variant}",
  "scheme": {{
    "primary": "{primary}",
    "on_primary": "#003355",
    "primary_container": "#004a77",
    "on_primary_container": "#cce5ff",
    "secondary": "#b8c8d8",
    "on_secondary": "#233240",
    "secondary_container": "#394857",
    "on_secondary_container": "#d4e4f4",
    "tertiary": "#d0c0e8",
    "on_tertiary": "#362b4a",
    "tertiary_container": "#4d4162",
    "on_tertiary_container": "#ecdcff",
    "error": "#ffb4ab",
    "on_error": "#690005",
    "error_container": "#93000a",
    "on_error_container": "#ffdad6",
    "surface": "#111318",
    "surface_container_lowest": "#0c0e13",
    "surface_container_low": "#191c20",
    "surface_container": "#1d2024",
    "surface_container_high": "#282a2f",
    "surface_container_highest": "#33353a",
    "on_surface": "#e2e2e9",
    "on_surface_variant": "#c3c6cf",
    "outline": "#8d9199",
    "outline_variant": "#43474e",
    "signal_warn": "#f4c462",
    "signal_info": "#7dc4ff"
  }}
}}"##
        )
    }

    #[test]
    fn parses_triton_palette_json_for_dark_and_light() {
        let dark = parse_triton_palette(&sample_palette_json("dark", "#99ccff")).unwrap();
        assert_eq!(dark.variant, Variant::Dark);
        assert_eq!(dark.scheme.primary, Color::from_rgb8(0x99, 0xcc, 0xff));
        assert_eq!(dark.scheme.surface, Color::from_rgb8(0x11, 0x13, 0x18));

        let light = parse_triton_palette(&sample_palette_json("light", "#1155aa")).unwrap();
        assert_eq!(light.variant, Variant::Light);
        assert_eq!(light.scheme.primary, Color::from_rgb8(0x11, 0x55, 0xaa));
    }

    #[test]
    fn rejects_invalid_variant_or_hex() {
        assert!(parse_triton_palette(&sample_palette_json("sepia", "#99ccff")).is_none());
        assert!(parse_triton_palette(&sample_palette_json("dark", "99ccff")).is_none());
        // 6 UTF-8 bytes ("ééé" = 3 × 2 bytes) must not panic on slicing.
        assert!(parse_triton_palette(&sample_palette_json("dark", "#ééé")).is_none());
        assert!(parse_triton_palette("{}").is_none());
    }
}
