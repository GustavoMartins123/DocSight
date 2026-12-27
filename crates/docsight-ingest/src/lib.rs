use docsight_core::{DocsightError, Document, DocumentFormat, DocumentSource, ResourceBudget};
use docsight_layout::{LaidOutDocument, layout_docx, layout_docx_with_budget};
pub use docsight_ooxml::{DocxArchive, MediaPolicy};
use docsight_ooxml::{
    parse_docx, parse_docx_from_archive, parse_docx_with_budget,
    parse_docx_with_media_policy_and_budget,
};
use docsight_pdf::PdfDocument;
use std::sync::Arc;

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
        DocumentFormat::Docx => Ok((*ingest_docx_with_budget(source, budget)?.document).clone()),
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

pub fn ingest_docx_with_archive(
    source: &DocumentSource,
) -> Result<(LaidOutDocument, DocxArchive), DocsightError> {
    ingest_docx_with_archive_and_budget(source, &ResourceBudget::default())
}

pub fn ingest_docx_with_archive_and_budget(
    source: &DocumentSource,
    budget: &ResourceBudget,
) -> Result<(LaidOutDocument, DocxArchive), DocsightError> {
    budget.validate()?;
    let mut archive = DocxArchive::open_from_source(Arc::clone(source.source()), budget)?;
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
            let document = PdfDocument::open_with_password_and_budget(source, password, budget)?
                .to_document()?;
            docsight_core::validate_canonical(&document)?;
            document
        }
    };
    Ok(document)
}

pub fn runtime_limits_for_budget(budget: &ResourceBudget) -> Vec<IngestionLimit> {
    let mut limits: Vec<IngestionLimit> = INGESTION_LIMITS.to_vec();
    let opt_in = [
        budget.max_document_bytes.map(|value| IngestionLimit {
            name: "document_bytes",
            applies_to: "docx,pdf",
            value,
            unit: "bytes",
            effect: "the document is rejected before parsing",
        }),
        budget.max_package_entries.map(|value| IngestionLimit {
            name: "package_entries",
            applies_to: "docx",
            value: value as u64,
            unit: "entries",
            effect: "the package is rejected before any part is read",
        }),
        budget
            .max_package_uncompressed_bytes
            .map(|value| IngestionLimit {
                name: "package_uncompressed_bytes",
                applies_to: "docx",
                value,
                unit: "bytes",
                effect: "the package is rejected before any part is read",
            }),
        budget.max_xml_part_bytes.map(|value| IngestionLimit {
            name: "xml_part_bytes",
            applies_to: "docx",
            value,
            unit: "bytes",
            effect: "the part is rejected and the document is not parsed",
        }),
        budget.max_binary_part_bytes.map(|value| IngestionLimit {
            name: "binary_part_bytes",
            applies_to: "docx",
            value,
            unit: "bytes",
            effect: "the part is rejected and the document is not parsed",
        }),
        budget.max_pages.map(|value| IngestionLimit {
            name: "layout_pages",
            applies_to: "docx",
            value: u64::from(value),
            unit: "pages",
            effect: "layout stops and the document is rejected",
        }),
        budget.max_pages.map(|value| IngestionLimit {
            name: "pdf_pages",
            applies_to: "pdf",
            value: u64::from(value),
            unit: "pages",
            effect: "the document is rejected while the page tree is collected",
        }),
        budget.max_font_bytes.map(|value| IngestionLimit {
            name: "font_bytes",
            applies_to: "docx,pdf",
            value,
            unit: "bytes",
            effect: "the font file is rejected before parsing",
        }),
        budget.max_font_files.map(|value| IngestionLimit {
            name: "font_files",
            applies_to: "docx,pdf",
            value: value as u64,
            unit: "files",
            effect: "external font directory loading stops and fails explicitly",
        }),
        budget.max_font_bytes.map(|value| IngestionLimit {
            name: "pdf_font_bytes",
            applies_to: "pdf",
            value,
            unit: "bytes",
            effect: "the embedded font program is rejected",
        }),
        budget.max_raster_pixels.map(|value| IngestionLimit {
            name: "raster_pixels",
            applies_to: "docx,pdf",
            value,
            unit: "pixels",
            effect: "the raster request is rejected before allocation",
        }),
    ];
    for entry in opt_in.into_iter().flatten() {
        limits.push(entry);
    }
    limits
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
        name: "package_compression_ratio",
        applies_to: "docx",
        value: docsight_ooxml::MAX_COMPRESSION_RATIO,
        unit: "ratio",
        effect: "the package is rejected before any part is read",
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
        name: "layout_stabilization_passes",
        applies_to: "docx",
        value: docsight_layout::MAX_LAYOUT_STABILIZATION_PASSES as u64,
        unit: "passes",
        effect: "pagination stabilization stops and the document is rejected",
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
        name: "jpeg_progressive_scans",
        applies_to: "docx",
        value: docsight_core::MAX_JPEG_SCANS as u64,
        unit: "scans",
        effect: "decoding fails closed with a malformed-document error",
    },
];
