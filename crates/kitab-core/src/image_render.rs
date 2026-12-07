// SPDX-License-Identifier: AGPL-3.0-or-later

//! Display choices for embedded PDF bitmaps. Output pixel and cache budgets still apply.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ImageDecodeQuality {
    #[default]
    Automatic,
    High,
    Full,
}

impl ImageDecodeQuality {
    pub const ALL: [Self; 3] = [Self::Automatic, Self::High, Self::Full];
    pub fn id(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::High => "high",
            Self::Full => "full",
        }
    }
    pub fn from_id(id: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|value| value.id() == id)
            .unwrap_or_default()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::High => "High",
            Self::Full => "Original",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ImageScaling {
    Nearest,
    #[default]
    Bilinear,
    /// Area prefilter for minification, followed by bilinear sampling.
    Area,
}

impl ImageScaling {
    pub const ALL: [Self; 3] = [Self::Nearest, Self::Bilinear, Self::Area];
    pub fn id(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::Bilinear => "bilinear",
            Self::Area => "area",
        }
    }
    pub fn from_id(id: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|value| value.id() == id)
            .unwrap_or_default()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Nearest => "Nearest neighbour",
            Self::Bilinear => "Smooth (bilinear)",
            Self::Area => "Antialiased (area)",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ImageRenderSettings {
    pub decode: ImageDecodeQuality,
    pub scaling: ImageScaling,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_settings_keep_safe_defaults() {
        assert_eq!(
            ImageDecodeQuality::from_id("future-mode"),
            ImageDecodeQuality::Automatic
        );
        assert_eq!(
            ImageScaling::from_id("future-filter"),
            ImageScaling::Bilinear
        );
        for value in ImageDecodeQuality::ALL {
            assert_eq!(ImageDecodeQuality::from_id(value.id()), value);
        }
        for value in ImageScaling::ALL {
            assert_eq!(ImageScaling::from_id(value.id()), value);
        }
    }
}
