use docsight_core::{DocsightError, DocumentSource, Rect};
use docsight_pdf::PdfDocument;
use docsight_render::{
    ContactSheetRequest, PreparedDocument, RenderRequest, RenderTarget, glyph_coverage_prepared,
    render_contact_sheet, render_pdf,
};

#[path = "../../../fixtures/pdf_fixture.rs"]
mod pdf_fixture;

#[test]
fn renders_page_region_and_object_through_one_pipeline() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(pdf_fixture::sample_pdf_outlined())?;
    let page = render_pdf(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 144,
        },
    )?;
    assert_eq!(
        (page.metadata.width_px, page.metadata.height_px),
        (400, 200)
    );
    let region = render_pdf(
        &source,
        &RenderRequest {
            target: RenderTarget::Region {
                page: 1,
                bbox: Rect::new(10.0, 10.0, 110.0, 60.0)?,
            },
            dpi: 144,
        },
    )?;
    assert_eq!(
        (region.metadata.width_px, region.metadata.height_px),
        (200, 100)
    );
    let span = PdfDocument::open(&source)?.page(1)?.spans.remove(0);
    let object = render_pdf(
        &source,
        &RenderRequest {
            target: RenderTarget::Object {
                id: span.id.to_string(),
            },
            dpi: 144,
        },
    )?;
    assert_eq!(object.metadata.bbox, span.bbox);
    assert_eq!(&object.png()[..8], b"\x89PNG\r\n\x1a\n");
    Ok(())
}

#[test]
fn renders_pdf_contact_sheet_through_the_canonical_page_renderer() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(pdf_fixture::sample_pdf_outlined())?;
    let sheet = render_contact_sheet(
        &source,
        &ContactSheetRequest {
            pages: vec![1],
            dpi: 36,
        },
    )?;
    assert_eq!(sheet.metadata.pages, vec![1]);
    assert_eq!(sheet.metadata.media_type, "image/png");
    assert!(sheet.png().starts_with(b"\x89PNG\r\n\x1a\n"));
    Ok(())
}

#[test]
fn prepared_pdf_glyph_coverage_reflects_unmapped_codes() -> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (\\001\\002) Tj ET";
    let cmap = "begincmap\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap";
    let objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Font /Subtype /TrueType /BaseFont /Example /ToUnicode 6 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.as_bytes()),
        ),
        (
            format!("<< /Length {} >>", cmap.len()),
            Some(cmap.as_bytes()),
        ),
    ];
    let mut bytes = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, (header, stream)) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{header}\n", index + 1).as_bytes());
        if let Some(data) = stream {
            bytes.extend_from_slice(b"stream\n");
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(b"\nendstream\n");
        }
        bytes.extend_from_slice(b"endobj\n");
    }
    let xref = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    bytes.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    let source = DocumentSource::from_bytes(bytes)?;
    let prepared = PreparedDocument::open(&source, None)?;
    let coverage = glyph_coverage_prepared(&prepared)?;
    assert!((coverage - 0.5).abs() < 1e-5, "{coverage}");
    Ok(())
}
