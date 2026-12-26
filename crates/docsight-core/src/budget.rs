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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceBudget {
    pub max_memory_bytes: u64,
    pub max_cpu_secs: u64,
    pub max_wall_secs: u64,
    pub max_output_bytes: u64,
    pub max_document_bytes: u64,
    pub max_font_bytes: u64,
    pub max_pages: u32,
    pub max_objects: usize,
    pub max_raster_pixels: u64,
    pub max_contact_sheet_pages: usize,
    pub max_find_matches: Option<usize>,
    pub image_cache_bytes: usize,
    pub object_stream_cache_bytes: usize,
    pub font_cache_bytes: usize,
    pub glyph_cache_bytes: usize,
    pub shaping_cache_bytes: usize,
    pub max_package_entries: usize,
    pub max_package_uncompressed_bytes: u64,
    pub max_xml_part_bytes: u64,
    pub max_binary_part_bytes: u64,
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_cpu_secs: DEFAULT_MAX_CPU_SECS,
            max_wall_secs: DEFAULT_MAX_WALL_SECS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_document_bytes: DEFAULT_MAX_DOCUMENT_BYTES,
            max_font_bytes: DEFAULT_MAX_FONT_BYTES,
            max_pages: DEFAULT_MAX_PAGES,
            max_objects: DEFAULT_MAX_OBJECTS,
            max_raster_pixels: DEFAULT_MAX_RASTER_PIXELS,
            max_contact_sheet_pages: DEFAULT_MAX_CONTACT_SHEET_PAGES,
            max_find_matches: None,
            image_cache_bytes: DEFAULT_IMAGE_CACHE_BYTES,
            object_stream_cache_bytes: DEFAULT_OBJECT_STREAM_CACHE_BYTES,
            font_cache_bytes: DEFAULT_FONT_CACHE_BYTES,
            glyph_cache_bytes: DEFAULT_GLYPH_CACHE_BYTES,
            shaping_cache_bytes: DEFAULT_SHAPING_CACHE_BYTES,
            max_package_entries: DEFAULT_PACKAGE_ENTRIES,
            max_package_uncompressed_bytes: DEFAULT_PACKAGE_UNCOMPRESSED_BYTES,
            max_xml_part_bytes: DEFAULT_XML_PART_BYTES,
            max_binary_part_bytes: DEFAULT_BINARY_PART_BYTES,
        }
    }
}

impl ResourceBudget {
    pub fn validate(&self) -> Result<(), DocsightError> {
        require_nonzero_u64("max_memory_bytes", self.max_memory_bytes)?;
        require_fits_usize("max_memory_bytes", self.max_memory_bytes)?;
        require_nonzero_u64("max_cpu_secs", self.max_cpu_secs)?;
        self.max_cpu_secs
            .checked_mul(HUNDRED_NANOSECONDS_PER_SECOND)
            .and_then(|value| i64::try_from(value).ok())
            .ok_or_else(|| invalid_budget("max_cpu_secs exceeds platform timer range"))?;
        require_nonzero_u64("max_wall_secs", self.max_wall_secs)?;
        if i64::try_from(self.max_wall_secs).is_err() {
            return Err(invalid_budget("max_wall_secs exceeds platform timer range"));
        }
        require_nonzero_u64("max_output_bytes", self.max_output_bytes)?;
        require_add_one_u64("max_output_bytes", self.max_output_bytes)?;
        require_nonzero_u64("max_document_bytes", self.max_document_bytes)?;
        require_add_one_u64("max_document_bytes", self.max_document_bytes)?;
        require_nonzero_u64("max_font_bytes", self.max_font_bytes)?;
        require_add_one_u64("max_font_bytes", self.max_font_bytes)?;
        require_fits_usize("max_font_bytes", self.max_font_bytes)?;
        if self.max_pages == 0 {
            return Err(invalid_budget("max_pages must be at least 1"));
        }
        if self.max_objects == 0 {
            return Err(invalid_budget("max_objects must be at least 1"));
        }
        require_nonzero_u64("max_raster_pixels", self.max_raster_pixels)?;
        let rgba_bytes = self
            .max_raster_pixels
            .checked_mul(4)
            .ok_or_else(|| invalid_budget("max_raster_pixels overflows RGBA buffer size"))?;
        require_fits_usize("max_raster_pixels", rgba_bytes)?;
        if self.max_contact_sheet_pages == 0 {
            return Err(invalid_budget("max_contact_sheet_pages must be at least 1"));
        }
        if self.max_find_matches == Some(0) {
            return Err(invalid_budget(
                "max_find_matches must be at least 1 when set",
            ));
        }
        if self.max_package_entries == 0 {
            return Err(invalid_budget("max_package_entries must be at least 1"));
        }
        require_nonzero_u64(
            "max_package_uncompressed_bytes",
            self.max_package_uncompressed_bytes,
        )?;
        require_add_one_u64(
            "max_package_uncompressed_bytes",
            self.max_package_uncompressed_bytes,
        )?;
        require_nonzero_u64("max_xml_part_bytes", self.max_xml_part_bytes)?;
        require_add_one_u64("max_xml_part_bytes", self.max_xml_part_bytes)?;
        require_nonzero_u64("max_binary_part_bytes", self.max_binary_part_bytes)?;
        require_add_one_u64("max_binary_part_bytes", self.max_binary_part_bytes)?;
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

    pub fn bounded_find_matches(&self) -> usize {
        self.max_find_matches.unwrap_or(DEFAULT_MAX_FIND_MATCHES)
    }
}

fn require_nonzero_u64(name: &str, value: u64) -> Result<(), DocsightError> {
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
    fn defaults_and_custom_overrides_validate_cleanly() -> Result<(), DocsightError> {
        let defaults = ResourceBudget::default();
        defaults.validate()?;
        assert_eq!(defaults.max_find_matches, None);

        let expanded = ResourceBudget {
            max_memory_bytes: 2 * 1024 * 1024 * 1024,
            max_cpu_secs: 600,
            max_wall_secs: 1800,
            max_output_bytes: 256 * 1024 * 1024,
            max_document_bytes: 256 * 1024 * 1024,
            max_font_bytes: 64 * 1024 * 1024,
            max_pages: 50_000,
            max_objects: 500_000,
            max_raster_pixels: 100_000_000,
            max_contact_sheet_pages: 256,
            max_find_matches: Some(500_000),
            image_cache_bytes: 0,
            object_stream_cache_bytes: 0,
            font_cache_bytes: 0,
            glyph_cache_bytes: 0,
            shaping_cache_bytes: 0,
            max_package_entries: 10_000,
            max_package_uncompressed_bytes: 1024 * 1024 * 1024,
            max_xml_part_bytes: 64 * 1024 * 1024,
            max_binary_part_bytes: 256 * 1024 * 1024,
        };
        expanded.validate()?;

        let tightened = ResourceBudget {
            max_memory_bytes: 1024,
            max_cpu_secs: 1,
            max_wall_secs: 1,
            max_output_bytes: 1,
            max_document_bytes: 1,
            max_font_bytes: 1,
            max_pages: 1,
            max_objects: 1,
            max_raster_pixels: 1,
            max_contact_sheet_pages: 1,
            max_find_matches: Some(1),
            image_cache_bytes: 1,
            object_stream_cache_bytes: 1,
            font_cache_bytes: 1,
            glyph_cache_bytes: 1,
            shaping_cache_bytes: 1,
            max_package_entries: 1,
            max_package_uncompressed_bytes: 1,
            max_xml_part_bytes: 1,
            max_binary_part_bytes: 1,
        };
        tightened.validate()?;
        Ok(())
    }

    #[test]
    fn zero_and_overflowing_values_are_rejected() {
        let base = ResourceBudget::default();
        let cases = [
            ResourceBudget {
                max_memory_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_cpu_secs: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_cpu_secs: u64::MAX,
                ..base.clone()
            },
            ResourceBudget {
                max_wall_secs: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_wall_secs: u64::MAX,
                ..base.clone()
            },
            ResourceBudget {
                max_output_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_output_bytes: u64::MAX,
                ..base.clone()
            },
            ResourceBudget {
                max_document_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_font_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_pages: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_objects: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_raster_pixels: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_raster_pixels: u64::MAX,
                ..base.clone()
            },
            ResourceBudget {
                max_contact_sheet_pages: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_find_matches: Some(0),
                ..base.clone()
            },
            ResourceBudget {
                max_package_entries: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_package_uncompressed_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_xml_part_bytes: 0,
                ..base.clone()
            },
            ResourceBudget {
                max_binary_part_bytes: 0,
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
