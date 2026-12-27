use docsight_core::{DocumentFormat, DocumentSource, IR_SCHEMA_VERSION, canonical_violations};
use docsight_ingest::{ingest, ingest_docx};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("validation")
        .join(name)
}

#[test]
fn ingests_docx_through_layout() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open(fixture("sample_headings.docx"))?;
    let document = ingest(&source)?;

    assert_eq!(document.format, DocumentFormat::Docx);
    assert_eq!(document.version.schema_version, IR_SCHEMA_VERSION);
    assert!(
        !document.pages.is_empty(),
        "DOCX ingestion must return a paginated document"
    );
    assert!(
        document
            .blocks
            .iter()
            .all(|block| block.page.is_some() && block.bbox.is_some()),
        "every DOCX block must carry page placement and geometry after ingestion"
    );
    assert!(canonical_violations(&document).is_empty());
    Ok(())
}

#[test]
fn ingests_pdf_into_the_same_representation() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open(fixture("sample_semantic.pdf"))?;
    let document = ingest(&source)?;

    assert_eq!(document.format, DocumentFormat::Pdf);
    assert_eq!(document.version.schema_version, IR_SCHEMA_VERSION);
    assert!(!document.pages.is_empty());
    assert!(!document.blocks.is_empty());
    assert!(canonical_violations(&document).is_empty());
    Ok(())
}

#[test]
fn docx_layout_material_agrees_with_the_ingested_document() -> Result<(), Box<dyn std::error::Error>>
{
    let source = DocumentSource::open(fixture("sample_tables.docx"))?;
    let laid_out = ingest_docx(&source)?;
    let document = ingest(&source)?;

    assert_eq!(*laid_out.document, document);
    assert_eq!(laid_out.pages.len(), document.pages.len());
    Ok(())
}

#[test]
fn repeated_ingestion_is_deterministic() -> Result<(), Box<dyn std::error::Error>> {
    for name in ["sample_features.docx", "sample_semantic.pdf"] {
        let source = DocumentSource::open(fixture(name))?;
        let first = serde_json::to_vec(&ingest(&source)?)?;
        let second = serde_json::to_vec(&ingest(&source)?)?;
        assert_eq!(first, second, "{name} ingestion is not deterministic");
    }
    Ok(())
}

#[test]
fn rejects_bytes_that_identify_no_supported_format() {
    assert!(DocumentSource::from_bytes(b"not a document".to_vec()).is_err());
}

#[test]
fn publishes_every_declared_ingestion_limit() {
    use docsight_ingest::INGESTION_LIMITS;

    assert!(!INGESTION_LIMITS.is_empty());
    for limit in INGESTION_LIMITS {
        assert!(limit.value > 0, "{} declares a zero limit", limit.name);
        assert!(
            !limit.effect.is_empty(),
            "{} declares no effect",
            limit.name
        );
        assert!(
            limit
                .applies_to
                .split(',')
                .all(|format| matches!(format, "docx" | "pdf")),
            "{} declares an unknown format",
            limit.name
        );
    }

    let mut names: Vec<&str> = INGESTION_LIMITS.iter().map(|limit| limit.name).collect();
    let total = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), total, "ingestion limit names must be unique");
}

#[test]
fn declared_limits_match_the_enforced_constants() {
    use docsight_ingest::{INGESTION_LIMITS, runtime_limits_for_budget};

    let declared = |name: &str| {
        INGESTION_LIMITS
            .iter()
            .find(|limit| limit.name == name)
            .map(|limit| limit.value)
    };
    let expected: [(&str, u64); 9] = [
        (
            "package_compression_ratio",
            docsight_ooxml::MAX_COMPRESSION_RATIO,
        ),
        ("xml_element_depth", docsight_ooxml::MAX_XML_DEPTH as u64),
        (
            "xml_token_bytes",
            docsight_ooxml::MAX_XML_TOKEN_BYTES as u64,
        ),
        ("docx_style_depth", docsight_ooxml::MAX_STYLE_DEPTH as u64),
        ("docx_table_depth", docsight_ooxml::MAX_TABLE_DEPTH as u64),
        (
            "layout_stabilization_passes",
            docsight_layout::MAX_LAYOUT_STABILIZATION_PASSES as u64,
        ),
        (
            "pdf_postscript_glyph_outline_points",
            docsight_pdf::PDF_MAX_GLYPH_OUTLINE_POINTS as u64,
        ),
        (
            "pdf_identical_dictionary_duplicates",
            docsight_pdf::PDF_MAX_DICTIONARY_NORMALIZATIONS as u64,
        ),
        (
            "jpeg_progressive_scans",
            docsight_core::MAX_JPEG_SCANS as u64,
        ),
    ];
    for (name, value) in expected {
        assert_eq!(declared(name), Some(value), "{name}");
    }
    assert_eq!(declared("document_bytes"), None);
    assert_eq!(declared("font_bytes"), None);
    assert_eq!(declared("pdf_pages"), None);
    assert_eq!(declared("xml_nodes"), None);
    assert_eq!(INGESTION_LIMITS.len(), expected.len());

    let custom = docsight_core::ResourceBudget {
        max_document_bytes: Some(4096),
        max_font_bytes: Some(16 * 1024 * 1024),
        max_pages: Some(10),
        ..docsight_core::ResourceBudget::default()
    };
    let effective = runtime_limits_for_budget(&custom);
    let lookup = |name: &str| {
        effective
            .iter()
            .find(|limit| limit.name == name)
            .map(|limit| limit.value)
    };
    assert_eq!(lookup("document_bytes"), Some(4096));
    assert_eq!(lookup("font_bytes"), Some(16 * 1024 * 1024));
    assert_eq!(lookup("pdf_font_bytes"), Some(16 * 1024 * 1024));
    assert_eq!(lookup("layout_pages"), Some(10));
    assert_eq!(lookup("pdf_pages"), Some(10));
    assert_eq!(lookup("package_entries"), None);
}

#[test]
fn semantic_ingestion_and_layout_keep_source_identity_and_fonts_separate()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open(fixture("sample_headings.docx"))?;
    let semantic = docsight_ingest::ingest_semantic_with_password(&source, b"")?;
    assert!(semantic.pages.is_empty());
    assert!(
        semantic
            .blocks
            .iter()
            .all(|block| block.page.is_none() && block.bbox.is_none())
    );
    let laid = ingest_docx(&source)?;
    assert_eq!(
        semantic
            .blocks
            .iter()
            .map(|b| (&b.id, b.text(), &b.inline_runs))
            .collect::<Vec<_>>(),
        laid.document
            .blocks
            .iter()
            .map(|b| (&b.id, b.text(), &b.inline_runs))
            .collect::<Vec<_>>()
    );
    assert!(
        laid.pages
            .iter()
            .flat_map(|page| &page.runs)
            .all(|run| matches!(
                run.font_family.as_str(),
                "DejaVu Sans" | "Liberation Serif" | "Liberation Mono"
            ))
    );
    assert!(
        laid.document
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_FONT_NORMALIZED")
    );
    assert!(canonical_violations(&semantic).is_empty());
    Ok(())
}

#[test]
fn streaming_docx_ingestion_never_materializes_source_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open_streaming(fixture("sample_report.docx"))?;
    assert!(!source.is_materialized());
    let laid_out = docsight_ingest::ingest_docx_with_budget(
        &source,
        &docsight_core::ResourceBudget::default(),
    )?;
    assert!(!source.is_materialized());
    assert!(!laid_out.document.pages.is_empty());
    assert!(canonical_violations(&laid_out.document).is_empty());
    Ok(())
}

#[test]
fn streaming_pdf_ingestion_never_materializes_source_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open_streaming(fixture("sample_semantic.pdf"))?;
    assert!(!source.is_materialized());
    let document = docsight_ingest::ingest_with_password_and_budget(
        &source,
        b"",
        &docsight_core::ResourceBudget::default(),
    )?;
    assert!(!source.is_materialized());
    assert!(!document.pages.is_empty());
    assert!(!document.blocks.is_empty());
    assert!(canonical_violations(&document).is_empty());
    Ok(())
}
