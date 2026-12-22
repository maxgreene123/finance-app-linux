//! Accent colour and glass opacity from hyprland-settings' settings.json, read
//! the way the desktop shell reads them (quickshell's Settings.qml and
//! Theme.qml). A missing file, key, or invalid value means the default.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Red, green, blue.
pub type Rgb = [u8; 3];

/// Base fill; `Theme.solid` in ui/theme.slint.
const SOLID: Rgb = [0x18; 3];
/// `Theme.text` in ui/theme.slint.
const TEXT: Rgb = [0xf8; 3];
const DEFAULT_ACCENT: Rgb = [0x7c, 0xaf, 0xc2];
const DEFAULT_OPACITY: f64 = 0.45;
/// WCAG 2 minimum for non-text.
const NON_TEXT_CONTRAST: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystemTheme {
    /// Alpha of the window fill; 1 is opaque.
    pub glass_opacity: f64,
    pub accent: Rgb,
    /// Text on an accent fill.
    pub accent_text: Rgb,
    /// The accent drawn straight on the glass, light enough to see.
    pub accent_on_glass: Rgb,
}

impl SystemTheme {
    /// The theme in settings.json text. Invalid JSON gives the defaults.
    pub fn parse(json: &str) -> Self {
        let values: Value = serde_json::from_str(json).unwrap_or_default();
        let appearance = &values["appearance"];
        let glass = &appearance["glass"];
        let glass_opacity = if glass["enabled"].as_bool().unwrap_or(true) {
            glass["shell_opacity"]
                .as_f64()
                .map_or(DEFAULT_OPACITY, |v| v.clamp(0.1, 1.0))
        } else {
            1.0
        };
        let accent = appearance["accent_color"]
            .as_str()
            .and_then(parse_hex)
            .unwrap_or(DEFAULT_ACCENT);
        SystemTheme {
            glass_opacity,
            accent,
            accent_text: if contrast(accent, SOLID) >= contrast(accent, TEXT) {
                SOLID
            } else {
                TEXT
            },
            accent_on_glass: legible(accent, SOLID, NON_TEXT_CONTRAST),
        }
    }

    /// The theme in the file at `path`. An unreadable file gives the defaults.
    pub fn load(path: &Path) -> Self {
        Self::parse(&std::fs::read_to_string(path).unwrap_or_default())
    }
}

/// Where hyprland-settings saves, under `$XDG_CONFIG_HOME` or `~/.config`.
pub fn settings_path() -> PathBuf {
    let env = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env("HOME").unwrap_or_default()).join(".config"))
        .join("hyprland-settings/settings.json")
}

/// `#rrggbb` only.
fn parse_hex(value: &str) -> Option<Rgb> {
    let digits = value.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

/// WCAG 2 relative luminance.
fn luminance(color: Rgb) -> f64 {
    let [r, g, b] = color.map(|c| {
        let v = f64::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG 2 contrast ratio, 1 to 21.
fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

/// `color` when it is at least `ratio` lighter than the dark `base`, else
/// `color` with its HSL lightness raised just enough. Each channel grows with
/// lightness, so a binary search finds it.
fn legible(color: Rgb, base: Rgb, ratio: f64) -> Rgb {
    let goal = ratio * (luminance(base) + 0.05) - 0.05;
    if luminance(color) >= goal {
        return color;
    }
    let (hue, saturation, lightness) = to_hsl(color);
    let (mut low, mut high) = (lightness, 1.0);
    for _ in 0..16 {
        let mid = (low + high) / 2.0;
        if luminance(from_hsl(hue, saturation, mid)) >= goal {
            high = mid;
        } else {
            low = mid;
        }
    }
    from_hsl(hue, saturation, high)
}

/// Hue in sixths of a turn (0..6), saturation and lightness in 0..=1.
fn to_hsl(color: Rgb) -> (f64, f64, f64) {
    let [r, g, b] = color.map(|c| f64::from(c) / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (delta, lightness) = (max - min, (max + min) / 2.0);
    if delta == 0.0 {
        return (0.0, 0.0, lightness);
    }
    let hue = if max == r {
        ((g - b) / delta).rem_euclid(6.0)
    } else if max == g {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (
        hue,
        delta / (1.0 - (2.0 * lightness - 1.0).abs()),
        lightness,
    )
}

fn from_hsl(hue: f64, saturation: f64, lightness: f64) -> Rgb {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let second = chroma * (1.0 - (hue % 2.0 - 1.0).abs());
    let rgb = match hue as u8 {
        0 => [chroma, second, 0.0],
        1 => [second, chroma, 0.0],
        2 => [0.0, chroma, second],
        3 => [0.0, second, chroma],
        4 => [second, 0.0, chroma],
        _ => [chroma, 0.0, second],
    };
    rgb.map(|v| ((v + lightness - chroma / 2.0) * 255.0).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULTS: SystemTheme = SystemTheme {
        glass_opacity: 0.45,
        accent: DEFAULT_ACCENT,
        accent_text: SOLID,
        accent_on_glass: DEFAULT_ACCENT,
    };

    fn with_accent(accent: &str) -> SystemTheme {
        SystemTheme::parse(&format!(
            r#"{{"appearance":{{"accent_color":"{accent}"}}}}"#
        ))
    }

    fn opacity(glass: &str) -> f64 {
        SystemTheme::parse(&format!(r#"{{"appearance":{{"glass":{glass}}}}}"#)).glass_opacity
    }

    #[test]
    fn missing_or_invalid_input_gives_the_defaults() {
        for json in [
            "",
            "{",
            "null",
            "[]",
            "{}",
            r#"{"appearance":3}"#,
            r#"{"appearance":{"glass":[],"accent_color":7}}"#,
            r#"{"appearance":{"glass":{"enabled":"no","shell_opacity":"1"}}}"#,
        ] {
            assert_eq!(SystemTheme::parse(json), DEFAULTS, "{json}");
        }
    }

    #[test]
    fn load_follows_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(SystemTheme::load(&path), DEFAULTS);
        std::fs::write(&path, r##"{"appearance":{"accent_color":"#FFCC00"}}"##).unwrap();
        assert_eq!(SystemTheme::load(&path).accent, [0xff, 0xcc, 0x00]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(SystemTheme::load(&path), DEFAULTS);
    }

    #[test]
    fn opacity_is_clamped() {
        assert_eq!(opacity(r#"{"shell_opacity":0.7}"#), 0.7);
        assert_eq!(opacity(r#"{"shell_opacity":0}"#), 0.1);
        assert_eq!(opacity(r#"{"shell_opacity":-2}"#), 0.1);
        assert_eq!(opacity(r#"{"shell_opacity":5}"#), 1.0);
    }

    #[test]
    fn disabled_glass_is_opaque() {
        assert_eq!(opacity(r#"{"enabled":false,"shell_opacity":0.3}"#), 1.0);
    }

    #[test]
    fn bad_hex_gives_the_default_accent() {
        for accent in [
            "7cafc2", "#fff", "#12345g", "#+12345", "#1234567", "red", "#ééé",
        ] {
            assert_eq!(with_accent(accent), DEFAULTS, "{accent}");
        }
    }

    #[test]
    fn light_accent_gets_dark_text() {
        let theme = with_accent("#f0e0a0");
        assert_eq!(theme.accent_text, SOLID);
        assert_eq!(theme.accent_on_glass, theme.accent);
    }

    #[test]
    fn dark_accent_gets_light_text_and_is_lightened_on_glass() {
        let theme = with_accent("#203040");
        assert_eq!(theme.accent, [0x20, 0x30, 0x40]);
        assert_eq!(theme.accent_text, TEXT);
        let lightened = theme.accent_on_glass;
        assert!(contrast(lightened, SOLID) >= 3.0);
        assert!(contrast(lightened, SOLID) < 3.1);
        // Same hue: channels keep their order.
        assert!(lightened[0] < lightened[1] && lightened[1] < lightened[2]);
    }

    #[test]
    fn grey_and_saturated_accents_reach_the_contrast() {
        for accent in ["#000000", "#181818", "#0000ff", "#400000", "#300030"] {
            let lightened = with_accent(accent).accent_on_glass;
            assert!(contrast(lightened, SOLID) >= 3.0, "{accent}");
        }
    }

    #[test]
    fn default_accent_is_unchanged() {
        assert_eq!(with_accent("#7cafc2"), DEFAULTS);
    }
}
