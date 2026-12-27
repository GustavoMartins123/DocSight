use crate::{DocsightError, MAX_INSPECT_BYTES};
use serde::{Deserialize, Serialize};

pub const RESOURCE_BUDGET_ENV: &str = "DOCSIGHT_RESOURCE_BUDGET";

pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 768 * 1024 * 1024;
pub const DEFAULT_MAX_CPU_SECS: u64 = 30;
pub const DEFAULT_MAX_WALL_SECS: u64 = 120;
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_DOCUMENT_BYTES: u64 = MAX_INSPECT_BYTES;
pub const DEFAULT_MAX_FONT_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_PAGES: u32 = 10_000;
pub const DEFAULT_MAX_OBJECTS: usize = 100_000;
pub const DEFAULT_MAX_RASTER_PIXELS: u64 = 25_000_000;
pub const DEFAULT_MAX_CONTACT_SHEET_PAGES: usize = 64;
pub const DEFAULT_MAX_FIND_MATCHES: usize = 100_000;
pub const DEFAULT_IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_OBJECT_STREAM_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_FONT_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_GLYPH_CACHE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_SHAPING_CACHE_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_PACKAGE_ENTRIES: usize = 2_048;
pub const DEFAULT_PACKAGE_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_XML_PART_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_BINARY_PART_BYTES: u64 = 64 * 1024 * 1024;

const HUNDRED_NANOSECONDS_PER_SECOND: u64 = 10_000_000;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceBudget {
    pub max_memory_bytes: Option<u64>,
    pub max_cpu_secs: Option<u64>,
    pub max_wall_secs: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub max_document_bytes: Option<u64>,
    pub max_font_bytes: Option<u64>,
    pub max_font_files: Option<usize>,
    pub max_pages: Option<u32>,
    pub max_objects: Option<usize>,
    pub max_raster_pixels: Option<u64>,
    pub max_contact_sheet_pages: Option<usize>,
    pub max_find_matches: Option<usize>,
    pub image_cache_bytes: Option<usize>,
    pub object_stream_cache_bytes: Option<usize>,
    pub font_cache_bytes: Option<usize>,
    pub glyph_cache_bytes: Option<usize>,
    pub shaping_cache_bytes: Option<usize>,
    pub max_package_entries: Option<usize>,
    pub max_package_uncompressed_bytes: Option<u64>,
    pub max_xml_part_bytes: Option<u64>,
    pub max_binary_part_bytes: Option<u64>,
}

impl ResourceBudget {
    pub fn validate(&self) -> Result<(), DocsightError> {
        if let Some(value) = self.max_memory_bytes {
            require_nonzero_u64("max_memory_bytes", value)?;
            require_fits_usize("max_memory_bytes", value)?;
        }
        if let Some(value) = self.max_cpu_secs {
            require_nonzero_u64("max_cpu_secs", value)?;
            value
                .checked_mul(HUNDRED_NANOSECONDS_PER_SECOND)
                .and_then(|ticks| i64::try_from(ticks).ok())
                .ok_or_else(|| invalid_budget("max_cpu_secs exceeds platform timer range"))?;
        }
        if let Some(value) = self.max_wall_secs {
            require_nonzero_u64("max_wall_secs", value)?;
            if i64::try_from(value).is_err() {
                return Err(invalid_budget("max_wall_secs exceeds platform timer range"));
            }
        }
        if let Some(value) = self.max_output_bytes {
            require_nonzero_u64("max_output_bytes", value)?;
            require_add_one_u64("max_output_bytes", value)?;
        }
        if let Some(value) = self.max_document_bytes {
            require_nonzero_u64("max_document_bytes", value)?;
            require_add_one_u64("max_document_bytes", value)?;
        }
        if let Some(value) = self.max_font_bytes {
            require_nonzero_u64("max_font_bytes", value)?;
            require_add_one_u64("max_font_bytes", value)?;
            require_fits_usize("max_font_bytes", value)?;
        }
        if let Some(value) = self.max_font_files {
            require_nonzero_usize("max_font_files", value)?;
        }
        if self.max_pages == Some(0) {
            return Err(invalid_budget("max_pages must be at least 1"));
        }
        if let Some(value) = self.max_objects {
            require_nonzero_usize("max_objects", value)?;
        }
        if let Some(value) = self.max_raster_pixels {
            require_nonzero_u64("max_raster_pixels", value)?;
            let rgba_bytes = value
                .checked_mul(4)
                .ok_or_else(|| invalid_budget("max_raster_pixels overflows RGBA buffer size"))?;
            require_fits_usize("max_raster_pixels", rgba_bytes)?;
        }
        if let Some(value) = self.max_contact_sheet_pages {
            require_nonzero_usize("max_contact_sheet_pages", value)?;
        }
        if let Some(value) = self.max_find_matches {
            require_nonzero_usize("max_find_matches", value)?;
        }
        if let Some(value) = self.image_cache_bytes {
            require_nonzero_usize("image_cache_bytes", value)?;
        }
        if let Some(value) = self.object_stream_cache_bytes {
            require_nonzero_usize("object_stream_cache_bytes", value)?;
        }
        if let Some(value) = self.font_cache_bytes {
            require_nonzero_usize("font_cache_bytes", value)?;
        }
        if let Some(value) = self.glyph_cache_bytes {
            require_nonzero_usize("glyph_cache_bytes", value)?;
        }
        if let Some(value) = self.shaping_cache_bytes {
            require_nonzero_usize("shaping_cache_bytes", value)?;
        }
        if let Some(value) = self.max_package_entries {
            require_nonzero_usize("max_package_entries", value)?;
        }
        if let Some(value) = self.max_package_uncompressed_bytes {
            require_nonzero_u64("max_package_uncompressed_bytes", value)?;
            require_add_one_u64("max_package_uncompressed_bytes", value)?;
        }
        if let Some(value) = self.max_xml_part_bytes {
            require_nonzero_u64("max_xml_part_bytes", value)?;
            require_add_one_u64("max_xml_part_bytes", value)?;
        }
        if let Some(value) = self.max_binary_part_bytes {
            require_nonzero_u64("max_binary_part_bytes", value)?;
            require_add_one_u64("max_binary_part_bytes", value)?;
        }
        Ok(())
    }

    pub fn from_env() -> Result<Option<Self>, DocsightError> {
        let Some(raw) = std::env::var_os(RESOURCE_BUDGET_ENV) else {
            return Ok(None);
        };
        let text = raw
            .to_str()
            .ok_or_else(|| invalid_budget("RESOURCE_BUDGET env var is not valid UTF-8"))?;
        let budget: Self = serde_json::from_str(text)
            .map_err(|error| invalid_budget(format!("invalid RESOURCE_BUDGET JSON: {error}")))?;
        budget.validate()?;
        Ok(Some(budget))
    }

    pub fn bounded_find_matches(&self) -> Option<usize> {
        self.max_find_matches
    }
}

fn require_nonzero_u64(name: &str, value: u64) -> Result<(), DocsightError> {
    if value == 0 {
        return Err(invalid_budget(format!("{name} must be at least 1")));
    }
    Ok(())
}

fn require_nonzero_usize(name: &str, value: usize) -> Result<(), DocsightError> {
    if value == 0 {
        return Err(invalid_budget(format!("{name} must be at least 1")));
    }
    Ok(())
}

fn require_add_one_u64(name: &str, value: u64) -> Result<(), DocsightError> {
    if value.checked_add(1).is_none() {
        return Err(invalid_budget(format!("{name} overflows read bound")));
    }
    Ok(())
}

fn require_fits_usize(name: &str, value: u64) -> Result<(), DocsightError> {
    if usize::try_from(value).is_err() {
        return Err(invalid_budget(format!(
            "{name} exceeds platform pointer range"
        )));
    }
    Ok(())
}

fn invalid_budget(message: impl Into<String>) -> DocsightError {
    DocsightError::InvalidArgument {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::ResourceBudget;
    use crate::DocsightError;

    #[test]
    fn defaults_are_unbounded_and_custom_overrides_validate_cleanly() -> Result<(), DocsightError> {
        let defaults = ResourceBudget::default();
        defaults.validate()?;
        assert_eq!(defaults.max_memory_bytes, None);
        assert_eq!(defaults.max_cpu_secs, None);
        assert_eq!(defaults.max_wall_secs, None);
        assert_eq!(defaults.max_output_bytes, None);
        assert_eq!(defaults.max_document_bytes, None);
        assert_eq!(defaults.max_font_bytes, None);
        assert_eq!(defaults.max_font_files, None);
        assert_eq!(defaults.max_pages, None);
        assert_eq!(defaults.max_objects, None);
        assert_eq!(defaults.max_raster_pixels, None);
        assert_eq!(defaults.max_contact_sheet_pages, None);
        assert_eq!(defaults.max_find_matches, None);
        assert_eq!(defaults.image_cache_bytes, None);
        assert_eq!(defaults.object_stream_cache_bytes, None);
        assert_eq!(defaults.font_cache_bytes, None);
        assert_eq!(defaults.glyph_cache_bytes, None);
        assert_eq!(defaults.shaping_cache_bytes, None);
        assert_eq!(defaults.max_package_entries, None);
        assert_eq!(defaults.max_package_uncompressed_bytes, None);
        assert_eq!(defaults.max_xml_part_bytes, None);
        assert_eq!(defaults.max_binary_part_bytes, None);

        let expanded = ResourceBudget {
            max_memory_bytes: Some(2 * 1024 * 1024 * 1024),
            max_cpu_secs: Some(600),
            max_wall_secs: Some(1800),
            max_output_bytes: Some(256 * 1024 * 1024),
            max_document_bytes: Some(256 * 1024 * 1024),
            max_font_bytes: Some(64 * 1024 * 1024),
            max_font_files: Some(512),
            max_pages: Some(50_000),
            max_objects: Some(500_000),
            max_raster_pixels: Some(100_000_000),
            max_contact_sheet_pages: Some(256),
            max_find_matches: Some(500_000),
            image_cache_bytes: Some(16 * 1024 * 1024),
            object_stream_cache_bytes: Some(8 * 1024 * 1024),
            font_cache_bytes: Some(16 * 1024 * 1024),
            glyph_cache_bytes: Some(8 * 1024 * 1024),
            shaping_cache_bytes: Some(4 * 1024 * 1024),
            max_package_entries: Some(10_000),
            max_package_uncompressed_bytes: Some(1024 * 1024 * 1024),
            max_xml_part_bytes: Some(64 * 1024 * 1024),
            max_binary_part_bytes: Some(256 * 1024 * 1024),
        };
        expanded.validate()?;

        let tightened = ResourceBudget {
            max_memory_bytes: Some(1024),
            max_cpu_secs: Some(1),
            max_wall_secs: Some(1),
            max_output_bytes: Some(1),
            max_document_bytes: Some(1),
            max_font_bytes: Some(1),
            max_font_files: Some(1),
            max_pages: Some(1),
            max_objects: Some(1),
            max_raster_pixels: Some(1),
            max_contact_sheet_pages: Some(1),
            max_find_matches: Some(1),
            image_cache_bytes: Some(1),
            object_stream_cache_bytes: Some(1),
            font_cache_bytes: Some(1),
            glyph_cache_bytes: Some(1),
            shaping_cache_bytes: Some(1),
            max_package_entries: Some(1),
            max_package_uncompressed_bytes: Some(1),
            max_xml_part_bytes: Some(1),
            max_binary_part_bytes: Some(1),
        };
        tightened.validate()?;
        Ok(())
    }

    #[test]
    fn zero_and_overflowing_values_are_rejected() {
        let base = ResourceBudget::default();
        let cases = [
            ResourceBudget {
                max_memory_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_cpu_secs: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_cpu_secs: Some(u64::MAX),
                ..base.clone()
            },
            ResourceBudget {
                max_wall_secs: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_wall_secs: Some(u64::MAX),
                ..base.clone()
            },
            ResourceBudget {
                max_output_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_output_bytes: Some(u64::MAX),
                ..base.clone()
            },
            ResourceBudget {
                max_document_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_font_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_font_files: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_pages: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_objects: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_raster_pixels: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_raster_pixels: Some(u64::MAX),
                ..base.clone()
            },
            ResourceBudget {
                max_contact_sheet_pages: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_find_matches: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                image_cache_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                object_stream_cache_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                font_cache_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                glyph_cache_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                shaping_cache_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_package_entries: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_package_uncompressed_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_xml_part_bytes: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_binary_part_bytes: Some(0),
                ..base
            },
        ];
        for case in cases {
            assert!(matches!(
                case.validate(),
                Err(DocsightError::InvalidArgument { .. })
            ));
        }
    }
}
