//! Subtitle geometry uses pixels at 1080p. Colors are sRGB.
use crate::CoreError;
use serde::{Deserialize, Serialize};

pub const SUBTITLE_FONTS: [&str; 3] = ["Bangers", "Lilita One", "IBM Plex Sans"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitlePreset {
    pub name: String,
    pub style: SubtitleStyle,
}

impl SubtitlePreset {
    pub fn builtins() -> [Self; 2] {
        [
            Self {
                name: "Comic gold".into(),
                style: SubtitleStyle::comic(),
            },
            Self {
                name: "Blue pop".into(),
                style: SubtitleStyle::blue(),
            },
        ]
    }
}

pub fn valid_subtitle_font(name: &str) -> bool {
    valid_name(name, 128)
}

fn valid_name(name: &str, max_len: usize) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.chars().count() <= max_len
        && !name.contains(char::is_control)
}

pub(crate) fn validate_presets(presets: &[SubtitlePreset]) -> Result<(), CoreError> {
    let mut names = std::collections::HashSet::from(["custom".to_owned()]);
    for preset in &SubtitlePreset::builtins() {
        names.insert(preset.name.to_lowercase());
    }
    for preset in presets {
        if !valid_name(&preset.name, 64) {
            return Err(CoreError::validation(
                "Use a preset name with 1 to 64 characters.",
            ));
        }
        if !names.insert(preset.name.to_lowercase()) {
            return Err(CoreError::validation(
                "That preset name is in use. Choose another name.",
            ));
        }
        preset.style.validate()?;
    }
    Ok(())
}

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
        // A project may come from a machine with different installed families.
        if !valid_subtitle_font(&self.font) {
            return Err(CoreError::validation(
                "Use a font family name with 1 to 128 characters",
            ));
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
