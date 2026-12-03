// Theme keeps a complete semantic token catalog even when a token is first used only by tests.
#![allow(dead_code)]

use gpui::{Font, FontFeatures, font};
use std::sync::Arc;

pub const APP_BG: u32 = 0x080a0f;
pub const STREAM_BG: u32 = 0x000000;
pub const APP_BG_RAISED: u32 = 0x0d1017;
pub const SURFACE: u32 = 0x11151d;
pub const SURFACE_RAISED: u32 = 0x171c26;
pub const SURFACE_HOVER: u32 = 0x1c2330;
pub const SURFACE_ACTIVE: u32 = 0x243147;
pub const SURFACE_INSET: u32 = 0x0b0e14;
pub const OVERLAY: u32 = 0x10151fe6;
pub const OVERLAY_STRONG: u32 = 0x151b26f2;
pub const HUD_BG: u32 = 0x0d1119cc;
pub const HAIRLINE: u32 = 0x273041;
pub const HAIRLINE_SOFT: u32 = 0x1e2632;
pub const HAIRLINE_STRONG: u32 = 0x384458;
pub const GLASS_BORDER: u32 = 0xffffff22;
pub const TEXT: u32 = 0xf5f7fb;
pub const TEXT_SECONDARY: u32 = 0xaab3c2;
pub const TEXT_TERTIARY: u32 = 0x858fa0;
pub const TEXT_INVERSE: u32 = 0xffffff;
pub const ACCENT: u32 = 0x2a68d8;
pub const ACCENT_HOVER: u32 = 0x2f6fdd;
#[expect(dead_code, reason = "Keep the full interaction color scale.")]
pub const ACCENT_PRESSED: u32 = 0x245fc8;
pub const ACCENT_TEXT: u32 = 0x8fb5ff;
pub const ACCENT_SOFT: u32 = 0x2a68d826;
pub const SUCCESS: u32 = 0x38c987;
pub const SUCCESS_SOFT: u32 = 0x38c98724;
pub const WARNING: u32 = 0xf2b45c;
pub const WARNING_SOFT: u32 = 0xf2b45c24;
pub const ERROR: u32 = 0xff7069;
pub const ERROR_SOFT: u32 = 0xff706924;
pub const ERROR_BORDER: u32 = 0xff706966;
pub const ERROR_HOVER: u32 = 0xff706933;
pub const SCRIM: u32 = 0x00000099;
pub const NEUTRAL_PILL: u32 = 0x2a3140cc;

pub mod space {
    #[expect(dead_code, reason = "Keep the full spacing scale.")]
    pub const XXS: f32 = 2.0;
    #[expect(dead_code, reason = "Keep the full spacing scale.")]
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 12.0;
    #[expect(dead_code, reason = "Keep the full spacing scale.")]
    pub const LG: f32 = 16.0;
    #[expect(dead_code, reason = "Keep the full spacing scale.")]
    pub const XL: f32 = 24.0;
    #[expect(dead_code, reason = "Keep the full spacing scale.")]
    pub const XXL: f32 = 32.0;
}

pub mod radius {
    #[expect(dead_code, reason = "Keep the full corner radius scale.")]
    pub const SM: f32 = 8.0;
    #[expect(dead_code, reason = "Keep the full corner radius scale.")]
    pub const MD: f32 = 12.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 22.0;
    pub const SHEET: f32 = 28.0;
}

pub mod type_scale {
    pub const CAPTION: f32 = 11.0;
    pub const BODY_SMALL: f32 = 12.0;
    pub const BODY: f32 = 13.0;
    pub const TITLE: f32 = 15.0;
    pub const HEADING: f32 = 20.0;
    pub const DISPLAY: f32 = 28.0;
}

pub mod layout {
    pub const SIDEBAR_WIDTH: f32 = 330.0;
    pub const HOST_CARD_HEIGHT: f32 = 76.0;
    pub const STREAM_TOOLBAR_TOP: f32 = 12.0;
    pub const STREAM_MENU_TOP: f32 = 66.0;
    pub const STREAM_MENU_WIDTH: f32 = 272.0;
    pub const STREAM_RECONNECT_TOP: f32 = 58.0;
    pub const HUD_EDGE: f32 = 14.0;
    pub const TOAST_BOTTOM: f32 = 20.0;
    pub const CONNECT_CARD_WIDTH: f32 = 380.0;
    pub const SHEET_WIDTH: f32 = 440.0;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Health {
    Good,
    Warning,
    Error,
    Neutral,
}

pub fn health_color(health: Health) -> u32 {
    match health {
        Health::Good => SUCCESS,
        Health::Warning => WARNING,
        Health::Error => ERROR,
        Health::Neutral => TEXT_TERTIARY,
    }
}

pub fn health_soft_color(health: Health) -> u32 {
    match health {
        Health::Good => SUCCESS_SOFT,
        Health::Warning => WARNING_SOFT,
        Health::Error => ERROR_SOFT,
        Health::Neutral => NEUTRAL_PILL,
    }
}

pub fn tabular_font() -> Font {
    let mut numeric = font(".SystemUIFont");
    numeric.features = FontFeatures(Arc::new(vec![("tnum".into(), 1), ("lnum".into(), 1)]));
    numeric
}

#[cfg(test)]
fn channel(value: u32, shift: u32) -> f64 {
    f64::from(((value >> shift) & 0xff) as u8) / 255.0
}

#[cfg(test)]
fn linear_channel(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
pub fn relative_luminance(hex: u32) -> f64 {
    let r = linear_channel(channel(hex, 16));
    let g = linear_channel(channel(hex, 8));
    let b = linear_channel(channel(hex, 0));
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[cfg(test)]
pub fn contrast_ratio(foreground: u32, background: u32) -> f64 {
    let a = relative_luminance(foreground);
    let b = relative_luminance(background);
    let (light, dark) = if a >= b { (a, b) } else { (b, a) };
    (light + 0.05) / (dark + 0.05)
}

#[cfg(test)]
pub fn composite_hex(foreground_rgba: u32, background_rgb: u32) -> u32 {
    let alpha = channel(foreground_rgba, 0);
    let blend = |shift| {
        let fg = channel(foreground_rgba, shift);
        let bg = channel(background_rgb, shift);
        ((fg * alpha + bg * (1.0 - alpha)) * 255.0).round() as u32
    };
    (blend(16) << 16) | (blend(8) << 8) | blend(0)
}

pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return text.to_string();
    }
    let keep = max_chars - 1;
    let head = keep.div_ceil(2);
    let tail = keep / 2;
    format!(
        "{}…{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}

pub fn format_latency_ms(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "— ms".into();
    }
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{} ms", ms.round() as u32)
    }
}

pub fn latency_health(ms: f64) -> Health {
    if !ms.is_finite() || ms < 0.0 {
        Health::Neutral
    } else if ms <= 35.0 {
        Health::Good
    } else if ms <= 80.0 {
        Health::Warning
    } else {
        Health::Error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_text_pairs_meet_wcag_aa() {
        for (name, foreground, background) in [
            ("text on app", TEXT, APP_BG),
            ("text on surface", TEXT, SURFACE),
            ("secondary on surface", TEXT_SECONDARY, SURFACE),
            ("tertiary on surface", TEXT_TERTIARY, SURFACE),
            ("inverse on accent", TEXT_INVERSE, ACCENT),
            ("inverse on accent hover", TEXT_INVERSE, ACCENT_HOVER),
            ("accent text on surface", ACCENT_TEXT, SURFACE),
            ("success on surface", SUCCESS, SURFACE),
            ("warning on surface", WARNING, SURFACE),
            ("error on surface", ERROR, SURFACE),
        ] {
            assert!(
                contrast_ratio(foreground, background) >= 4.5,
                "{name} contrast is {:.2}",
                contrast_ratio(foreground, background)
            );
        }
    }

    #[test]
    fn translucent_overlays_keep_text_readable() {
        let overlay = composite_hex(OVERLAY, APP_BG);
        let hud = composite_hex(HUD_BG, 0x000000);
        assert!(contrast_ratio(TEXT, overlay) >= 4.5);
        assert!(contrast_ratio(TEXT, hud) >= 4.5);
    }

    #[test]
    fn tabular_font_enables_tabular_lining_numerals() {
        let features = tabular_font().features;
        let tags = features.tag_value_list();
        assert!(tags.contains(&("tnum".to_string(), 1)));
        assert!(tags.contains(&("lnum".to_string(), 1)));
    }

    #[test]
    fn middle_truncation_preserves_endpoint_identity() {
        assert_eq!(truncate_middle("short", 12), "short");
        assert_eq!(
            truncate_middle("very-long-host-name.tailnet.ts.net", 20),
            "very-long-…et.ts.net"
        );
        assert_eq!(truncate_middle("abc", 3), "abc");
    }

    #[test]
    fn latency_formatting_is_stable_and_thresholded() {
        assert_eq!(format_latency_ms(4.44), "4.4 ms");
        assert_eq!(format_latency_ms(24.2), "24 ms");
        assert_eq!(format_latency_ms(f64::NAN), "— ms");
        assert_eq!(latency_health(18.0), Health::Good);
        assert_eq!(latency_health(50.0), Health::Warning);
        assert_eq!(latency_health(120.0), Health::Error);
    }
}
