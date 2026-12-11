//! Subtitle geometry uses pixels at 1080p. Colors are sRGB.
use crate::CoreError;
use serde::{Deserialize, Serialize};

pub const SUBTITLE_FONTS: [&str; 3] = ["Bangers", "Lilita One", "IBM Plex Sans"];

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleStyle {
    pub font: String,
    pub size: u16,
    pub fill: String,
    pub inner_color: String,
    pub inner_px: u8,
    pub outer_color: String,
    pub outer_px: u8,
    pub shadow_color: String,
    pub shadow_px: u8,
    /// Distance from picture bottom as a percentage of picture height.
    pub bottom: u8,
    pub uppercase: bool,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self::comic()
    }
}

impl SubtitleStyle {
    pub fn comic() -> Self {
        Self {
            font: "Bangers".into(),
            size: 112,
            fill: "#FFE100".into(),
            inner_color: "#000000".into(),
            inner_px: 12,
            outer_color: "#FFFFFF".into(),
            outer_px: 7,
            shadow_color: "#000000".into(),
            shadow_px: 7,
            bottom: 9,
            uppercase: true,
        }
    }

    pub fn blue() -> Self {
        Self {
            font: "Lilita One".into(),
            size: 110,
            fill: "#6989D7".into(),
            inner_px: 9,
            outer_px: 0,
            shadow_px: 9,
            ..Self::comic()
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if !SUBTITLE_FONTS.contains(&self.font.as_str()) {
            return Err(CoreError::validation("Unknown subtitle font"));
        }
        if !(24..=180).contains(&self.size)
            || self.inner_px > 24
            || self.outer_px > 24
            || self.shadow_px > 30
            || self.bottom > 80
        {
            return Err(CoreError::validation(
                "Subtitle size, outline, shadow or position is out of range",
            ));
        }
        for color in [
            &self.fill,
            &self.inner_color,
            &self.outer_color,
            &self.shadow_color,
        ] {
            if color.len() != 7
                || !color.starts_with('#')
                || !color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            {
                return Err(CoreError::validation("Use #RRGGBB for subtitle colors"));
            }
        }
        Ok(())
    }
}
