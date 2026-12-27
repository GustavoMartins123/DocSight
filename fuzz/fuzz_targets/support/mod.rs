#![allow(dead_code)]

use docsight_core::{Document, DocumentSource, Overlay, OverlayKind, Rect, SourceSpan};
use docsight_layout::layout_docx;
use docsight_ooxml::parse_docx;
use std::io::{Cursor, Write};
use std::sync::OnceLock;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub const MAX_FUZZ_INPUT_BYTES: usize = 1024 * 1024;

pub fn bounded(data: &[u8]) -> &[u8] {
    &data[..data.len().min(MAX_FUZZ_INPUT_BYTES)]
}

pub fn mutate_base(base: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mutated = base.to_vec();
    if mutated.is_empty() {
        return mutated;
    }
    for chunk in bounded(data).chunks(3).take(16_384) {
        let [high, low, value] = chunk else {
            continue;
        };
        let index = ((usize::from(*high) << 8) | usize::from(*low)) % mutated.len();
        mutated[index] ^= *value;
    }
    mutated
}

pub fn mutate_tail(base: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mutated = base.to_vec();
    if mutated.is_empty() {
        return mutated;
    }
    let start = mutated.len() / 2;
    let span = mutated.len() - start;
    for chunk in bounded(data).chunks(3).take(16_384) {
        let [high, low, value] = chunk else {
            continue;
        };
        let index = start + ((usize::from(*high) << 8) | usize::from(*low)) % span;
        mutated[index] ^= *value;
    }
    mutated
}

pub fn docx_package(document: &[u8], parts: &[(&str, &[u8])]) -> Option<Vec<u8>> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options).ok()?;
    writer
        .write_all(b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>")
        .ok()?;
    writer.start_file("_rels/.rels", options).ok()?;
    writer
        .write_all(b"<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>")
        .ok()?;
    writer.start_file("word/document.xml", options).ok()?;
    writer.write_all(bounded(document)).ok()?;
    for (path, bytes) in parts {
        writer.start_file(path, options).ok()?;
        writer.write_all(bounded(bytes)).ok()?;
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

pub fn fixed_document_xml() -> &'static [u8] {
    b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>Fuzz anchor</w:t></w:r></w:p><w:sectPr/></w:body></w:document>"
}

pub fn parse_docx_bytes(bytes: Vec<u8>) {
    if let Ok(source) = DocumentSource::from_bytes(bytes) {
        let _ = parse_docx(&source);
    }
}

pub fn laid_out_fixed_document() -> Option<Document> {
    fixed_source_and_document().map(|(_, document)| document)
}

pub fn fixed_source_and_document() -> Option<(DocumentSource, Document)> {
    let bytes = docx_package(fixed_document_xml(), &[])?;
    let source = DocumentSource::from_bytes(bytes).ok()?;
    let document = parse_docx(&source).ok()?;
    let document = layout_docx(document).ok()?.document.as_ref().clone();
    Some((source, document))
}

pub fn xml_text(data: &[u8]) -> String {
    let mut text = String::new();
    for character in String::from_utf8_lossy(bounded(data)).chars() {
        match character {
            '&' => text.push_str("&amp;"),
            '<' => text.push_str("&lt;"),
            '>' => text.push_str("&gt;"),
            '\t' | '\n' | '\r' => text.push(character),
            value if value >= ' ' => text.push(value),
            _ => {}
        }
    }
    text
}

pub fn paragraph_document(data: &[u8]) -> Vec<u8> {
    format!(
        "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>{}</w:t></w:r></w:p><w:sectPr/></w:body></w:document>",
        xml_text(data)
    )
    .into_bytes()
}

pub fn pdf_with_content(content: &[u8]) -> Vec<u8> {
    let content = bounded(content);
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        {
            let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
            stream.extend_from_slice(content);
            stream.extend_from_slice(b"\nendstream");
            stream
        },
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

pub fn rich_multipage_docx_bytes() -> Option<Vec<u8>> {
    let content_types = br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/><Override PartName="/word/header1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/><Override PartName="/word/footer1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"/></Types>"#;
    let root_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let doc_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rIdNum" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/><Relationship Id="rIdHdr" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/><Relationship Id="rIdFtr" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/><Relationship Id="rIdLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.invalid/reference" TargetMode="External"/></Relationships>"#;
    let styles = br#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:styleId="Normal" w:default="1"><w:name w:val="Normal"/></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="Caption"><w:name w:val="caption"/><w:basedOn w:val="Normal"/></w:style></w:styles>"#;
    let numbering = br#"<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="1"/></w:num></w:numbering>"#;
    let header = br#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>Annual Ledger Header</w:t></w:r></w:p></w:hdr>"#;
    let footer = br#"<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>Page Footer Reference</w:t></w:r></w:p></w:ftr>"#;
    let document = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Quarterly Summary</w:t></w:r></w:p><w:p><w:r><w:t>Revenue rose 12 percent in Sao Paulo and Zurich.</w:t></w:r></w:p><w:p><w:pPr><w:numPr><w:numId w:val="1"/><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>First item: Cafe resume naive</w:t></w:r></w:p><w:p><w:pPr><w:numPr><w:numId w:val="1"/><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>Second item with </w:t></w:r><w:hyperlink r:id="rIdLink"><w:r><w:t>reference link</w:t></w:r></w:hyperlink></w:p><w:p><w:r><w:br w:type="page"/></w:r></w:p><w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Regional Metrics</w:t></w:r></w:p><w:tbl><w:tblGrid><w:gridCol w:w="3000"/><w:gridCol w:w="3000"/><w:gridCol w:w="3000"/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>Region</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Units</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Notes</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>North</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>420</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Steady</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Combined South</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Pending review</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:pPr><w:pStyle w:val="Caption"/></w:pPr><w:r><w:t>Table 1: Regional summary</w:t></w:r></w:p><w:p><w:r><w:br w:type="page"/></w:r></w:p><w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Closing Notes</w:t></w:r></w:p><w:p><w:r><w:t>Diacritics: Caf&#233; R&#233;sum&#233; Na&#239;ve &#252;ber S&#227;o Paulo.</w:t></w:r></w:p><w:p><w:r><w:t>Supplemental sample text for search and spatial relations.</w:t></w:r></w:p><w:sectPr><w:headerReference w:type="default" r:id="rIdHdr"/><w:footerReference w:type="default" r:id="rIdFtr"/><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440" w:header="720" w:footer="720"/></w:sectPr></w:body></w:document>"#;
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options).ok()?;
    writer.write_all(content_types).ok()?;
    writer.start_file("_rels/.rels", options).ok()?;
    writer.write_all(root_rels).ok()?;
    writer
        .start_file("word/_rels/document.xml.rels", options)
        .ok()?;
    writer.write_all(doc_rels).ok()?;
    writer.start_file("word/styles.xml", options).ok()?;
    writer.write_all(styles).ok()?;
    writer.start_file("word/numbering.xml", options).ok()?;
    writer.write_all(numbering).ok()?;
    writer.start_file("word/header1.xml", options).ok()?;
    writer.write_all(header).ok()?;
    writer.start_file("word/footer1.xml", options).ok()?;
    writer.write_all(footer).ok()?;
    writer.start_file("word/document.xml", options).ok()?;
    writer.write_all(document).ok()?;
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

pub fn rich_multipage_document() -> Option<&'static Document> {
    static DOC: OnceLock<Option<Document>> = OnceLock::new();
    DOC.get_or_init(|| {
        let bytes = rich_multipage_docx_bytes()?;
        let source = DocumentSource::from_bytes(bytes).ok()?;
        let parsed = parse_docx(&source).ok()?;
        let mut doc = layout_docx(parsed).ok()?.document.as_ref().clone();
        if let Some(page) = doc.pages.first_mut()
            && let Ok(id) = docsight_core::ObjectId::new("ov", &doc.sha256, "fuzz::watermark::1")
            && let Ok(bbox) = Rect::new(120.0, 320.0, 420.0, 360.0)
        {
            page.overlays.push(Overlay {
                id,
                kind: OverlayKind::Watermark,
                page: page.number,
                bbox: Some(bbox),
                text: "SAMPLE DRAFT".to_owned(),
                source: SourceSpan::new("fuzz::watermark[1]"),
                subtype: None,
                author: None,
                subject: None,
                modified: None,
                in_reply_to: None,
                quad_points: Vec::new(),
                confidence: None,
            });
        }
        Some(doc)
    })
    .as_ref()
}

pub fn proof_bundle_with_manifest(manifest: &[u8]) -> Option<Vec<u8>> {
    let source = docx_package(fixed_document_xml(), &[])?;
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default());
    writer.start_file("manifest.json", options).ok()?;
    writer.write_all(bounded(manifest)).ok()?;
    writer.start_file("source.bin", options).ok()?;
    writer.write_all(&source).ok()?;
    writer.finish().ok().map(|cursor| cursor.into_inner())
}
