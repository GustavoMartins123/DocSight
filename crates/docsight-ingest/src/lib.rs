use docsight_core::{DocsightError, Document, DocumentFormat, DocumentSource, ResourceBudget};
use docsight_layout::{LaidOutDocument, layout_docx, layout_docx_with_budget};
pub use docsight_ooxml::{DocxArchive, MediaPolicy};
use docsight_ooxml::{
    parse_docx, parse_docx_from_archive, parse_docx_with_budget,
    parse_docx_with_media_policy_and_budget,
};
use docsight_pdf::PdfDocument;

pub fn ingest(source: &DocumentSource) -> Result<Document, DocsightError> {
    ingest_with_password(source, b"")
}

pub fn ingest_with_password(
    source: &DocumentSource,
    password: &[u8],
) -> Result<Document, DocsightError> {
    ingest_with_password_and_budget(source, password, &ResourceBudget::default())
}

pub fn ingest_with_password_and_budget(
    source: &DocumentSource,
    password: &[u8],
    budget: &ResourceBudget,
) -> Result<Document, DocsightError> {
    budget.validate()?;
    match source.format() {
        DocumentFormat::Docx if !password.is_empty() => Err(DocsightError::InvalidArgument {
            message: "a PDF password cannot be applied to a DOCX document".to_owned(),
        }),
        DocumentFormat::Docx => Ok(ingest_docx_with_budget(source, budget)?.document),
        DocumentFormat::Pdf => {
            PdfDocument::open_with_password_and_budget(source, password, budget)?.to_document()
        }
    }
}

pub fn ingest_docx(source: &DocumentSource) -> Result<LaidOutDocument, DocsightError> {
    layout_docx(parse_docx(source)?)
}

pub fn ingest_docx_with_budget(
    source: &DocumentSource,
    budget: &ResourceBudget,
) -> Result<LaidOutDocument, DocsightError> {
    budget.validate()?;
    layout_docx_with_budget(parse_docx_with_budget(source, budget)?, budget)
}

pub fn ingest_docx_with_archive<'a>(
    source: &'a DocumentSource,
) -> Result<(LaidOutDocument, DocxArchive<'a>), DocsightError> {
    ingest_docx_with_archive_and_budget(source, &ResourceBudget::default())
}

pub fn ingest_docx_with_archive_and_budget<'a>(
    source: &'a DocumentSource,
    budget: &ResourceBudget,
) -> Result<(LaidOutDocument, DocxArchive<'a>), DocsightError> {
    budget.validate()?;
    let mut archive = DocxArchive::open_with_budget(source.bytes(), budget)?;
    let document = parse_docx_from_archive(source, &mut archive, MediaPolicy::HashAndLoad)?;
    let laid_out = layout_docx_with_budget(document, budget)?;
    Ok((laid_out, archive))
}

pub fn ingest_semantic_with_password(
    source: &DocumentSource,
    password: &[u8],
) -> Result<Document, DocsightError> {
    ingest_semantic_with_media_policy(source, password, MediaPolicy::Skip)
}

pub fn ingest_semantic_with_media_policy(
    source: &DocumentSource,
    password: &[u8],
    media_policy: MediaPolicy,
) -> Result<Document, DocsightError> {
    ingest_semantic_with_media_policy_and_budget(
        source,
        password,
        media_policy,
        &ResourceBudget::default(),
    )
}

pub fn ingest_semantic_with_media_policy_and_budget(
    source: &DocumentSource,
    password: &[u8],
    media_policy: MediaPolicy,
    budget: &ResourceBudget,
) -> Result<Document, DocsightError> {
    budget.validate()?;
    let document = match source.format() {
        DocumentFormat::Docx if !password.is_empty() => {
            return Err(DocsightError::InvalidArgument {
                message: "a PDF password cannot be applied to a DOCX document".to_owned(),
            });
        }
        DocumentFormat::Docx => {
            parse_docx_with_media_policy_and_budget(source, media_policy, budget)?
        }
        DocumentFormat::Pdf => {
            PdfDocument::open_with_password_and_budget(source, password, budget)?.to_document()?
        }
    };
    docsight_core::validate_canonical(&document)?;
    Ok(document)
}

pub fn runtime_limits_for_budget(budget: &ResourceBudget) -> Vec<IngestionLimit> {
    INGESTION_LIMITS
        .iter()
        .copied()
        .map(|mut entry| {
            entry.value = match entry.name {
                "document_bytes" => budget.max_document_bytes,
                "package_entries" => budget.max_package_entries as u64,
                "package_uncompressed_bytes" => budget.max_package_uncompressed_bytes,
                "xml_part_bytes" => budget.max_xml_part_bytes,
                "binary_part_bytes" => budget.max_binary_part_bytes,
                "layout_pages" | "pdf_pages" => u64::from(budget.max_pages),
                "font_bytes" | "pdf_font_bytes" => budget.max_font_bytes,
                "raster_pixels" => budget.max_raster_pixels,
                _ => entry.value,
            };
            entry
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct IngestionLimit {
    pub name: &'static str,
    pub applies_to: &'static str,
    pub value: u64,
    pub unit: &'static str,
    pub effect: &'static str,
}

pub const INGESTION_LIMITS: &[IngestionLimit] = &[
    IngestionLimit {
        name: "document_bytes",
        applies_to: "docx,pdf",
        value: docsight_core::MAX_INSPECT_BYTES,
        unit: "bytes",
        effect: "the document is rejected before parsing",
    },
    IngestionLimit {
        name: "package_entries",
        applies_to: "docx",
        value: docsight_ooxml::MAX_PACKAGE_ENTRIES as u64,
        unit: "entries",
        effect: "the package is rejected before any part is read",
    },
    IngestionLimit {
        name: "package_uncompressed_bytes",
        applies_to: "docx",
        value: docsight_ooxml::MAX_TOTAL_UNCOMPRESSED_BYTES,
        unit: "bytes",
        effect: "the package is rejected before any part is read",
    },
    IngestionLimit {
        name: "package_compression_ratio",
        applies_to: "docx",
        value: docsight_ooxml::MAX_COMPRESSION_RATIO,
        unit: "ratio",
        effect: "the package is rejected before any part is read",
    },
    IngestionLimit {
        name: "xml_part_bytes",
        applies_to: "docx",
        value: docsight_ooxml::MAX_XML_PART_BYTES,
        unit: "bytes",
        effect: "the part is rejected and the document is not parsed",
    },
    IngestionLimit {
        name: "binary_part_bytes",
        applies_to: "docx",
        value: docsight_ooxml::MAX_BINARY_PART_BYTES,
        unit: "bytes",
        effect: "the part is rejected and the document is not parsed",
    },
    IngestionLimit {
        name: "xml_element_depth",
        applies_to: "docx",
        value: docsight_ooxml::MAX_XML_DEPTH as u64,
        unit: "elements",
        effect: "the part is rejected and the document is not parsed",
    },
    IngestionLimit {
        name: "xml_token_bytes",
        applies_to: "docx",
        value: docsight_ooxml::MAX_XML_TOKEN_BYTES as u64,
        unit: "bytes",
        effect: "the part is rejected and the document is not parsed",
    },
    IngestionLimit {
        name: "docx_style_depth",
        applies_to: "docx",
        value: docsight_ooxml::MAX_STYLE_DEPTH as u64,
        unit: "styles",
        effect: "style inheritance resolution stops and the document is rejected",
    },
    IngestionLimit {
        name: "docx_table_depth",
        applies_to: "docx",
        value: docsight_ooxml::MAX_TABLE_DEPTH as u64,
        unit: "tables",
        effect: "nested table parsing stops and the document is rejected",
    },
    IngestionLimit {
        name: "docx_section_columns",
        applies_to: "docx",
        value: docsight_ooxml::MAX_SECTION_COLUMNS as u64,
        unit: "columns",
        effect: "the section property is rejected as malformed",
    },
    IngestionLimit {
        name: "docx_table_rows",
        applies_to: "docx",
        value: docsight_layout::MAX_TABLE_ROWS as u64,
        unit: "rows",
        effect: "table layout stops and the document is rejected",
    },
    IngestionLimit {
        name: "docx_table_columns",
        applies_to: "docx",
        value: docsight_layout::MAX_TABLE_COLUMNS as u64,
        unit: "columns",
        effect: "table layout stops and the document is rejected",
    },
    IngestionLimit {
        name: "layout_pages",
        applies_to: "docx",
        value: docsight_layout::MAX_LAYOUT_PAGES as u64,
        unit: "pages",
        effect: "layout stops and the document is rejected",
    },
    IngestionLimit {
        name: "layout_stabilization_passes",
        applies_to: "docx",
        value: docsight_layout::MAX_LAYOUT_STABILIZATION_PASSES as u64,
        unit: "passes",
        effect: "pagination stabilization stops and the document is rejected",
    },
    IngestionLimit {
        name: "font_bytes",
        applies_to: "docx,pdf",
        value: docsight_fonts::MAX_FONT_BYTES,
        unit: "bytes",
        effect: "the font file is rejected before parsing",
    },
    IngestionLimit {
        name: "font_files",
        applies_to: "docx,pdf",
        value: docsight_fonts::MAX_FONT_FILES as u64,
        unit: "files",
        effect: "external font directory loading stops and fails explicitly",
    },
    IngestionLimit {
        name: "shaping_characters",
        applies_to: "docx,pdf",
        value: docsight_fonts::MAX_SHAPING_CHARACTERS as u64,
        unit: "characters",
        effect: "text shaping stops and fails explicitly",
    },
    IngestionLimit {
        name: "glyph_raster_pixels",
        applies_to: "docx,pdf",
        value: docsight_fonts::MAX_GLYPH_RASTER_PIXELS as u64,
        unit: "pixels",
        effect: "glyph rasterization stops before allocating the bitmap buffer",
    },
    IngestionLimit {
        name: "pdf_pages",
        applies_to: "pdf",
        value: docsight_pdf::MAX_PAGES as u64,
        unit: "pages",
        effect: "the document is rejected while the page tree is collected",
    },
    IngestionLimit {
        name: "pdf_page_annotations",
        applies_to: "pdf",
        value: docsight_pdf::MAX_ANNOTATIONS as u64,
        unit: "annotations",
        effect: "the document is rejected while the page tree is collected",
    },
    IngestionLimit {
        name: "pdf_content_operations",
        applies_to: "pdf",
        value: docsight_pdf::PDF_MAX_CONTENT_OPERATIONS as u64,
        unit: "operations",
        effect: "the page content stream is rejected",
    },
    IngestionLimit {
        name: "pdf_font_bytes",
        applies_to: "pdf",
        value: docsight_pdf::PDF_MAX_FONT_BYTES as u64,
        unit: "bytes",
        effect: "the embedded font program is rejected",
    },
    IngestionLimit {
        name: "pdf_postscript_glyph_outline_points",
        applies_to: "pdf",
        value: docsight_pdf::PDF_MAX_GLYPH_OUTLINE_POINTS as u64,
        unit: "outline_vertices",
        effect: "the embedded Type1 or CFF glyph is rejected when its flattened outline, including closure vertices, exceeds the limit",
    },
    IngestionLimit {
        name: "pdf_identical_dictionary_duplicates",
        applies_to: "pdf",
        value: docsight_pdf::PDF_MAX_DICTIONARY_NORMALIZATIONS as u64,
        unit: "source_occurrences",
        effect: "normalization stops at the limit; conflicting duplicate values remain malformed-document errors",
    },
    IngestionLimit {
        name: "pdf_inferred_table_cells",
        applies_to: "pdf",
        value: docsight_pdf::PDF_MAX_INFERRED_TABLE_CELLS as u64,
        unit: "grid_cells",
        effect: "table inference stops before allocating a candidate grid larger than the declared limit",
    },
    IngestionLimit {
        name: "raster_pixels",
        applies_to: "docx,pdf",
        value: docsight_pdf::PDF_MAX_RASTER_PIXELS,
        unit: "pixels",
        effect: "the raster request is rejected before allocation",
    },
    IngestionLimit {
        name: "embedded_image_pixels",
        applies_to: "docx",
        value: docsight_core::MAX_IMAGE_PIXELS,
        unit: "pixels",
        effect: "the embedded image is not decoded and the figure is rendered as a placeholder",
    },
    IngestionLimit {
        name: "jpeg_progressive_scans",
        applies_to: "docx",
        value: docsight_core::MAX_JPEG_SCANS as u64,
        unit: "scans",
        effect: "the embedded JPEG is not decoded and the figure is rendered as a placeholder",
    },
];
