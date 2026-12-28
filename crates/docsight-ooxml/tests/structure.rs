use docsight_core::{BlockContent, BlockKind, DocsightError, DocumentSource};
use docsight_ooxml::parse_docx;
use std::io::{Cursor, Write};
use zip::CompressionMethod;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn package(
    document: &str,
    styles: Option<&str>,
    numbering: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    let mut ct = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>"#,
    );
    if styles.is_some() {
        ct.push_str(r#"<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>"#);
    }
    if numbering.is_some() {
        ct.push_str(r#"<Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/>"#);
    }
    ct.push_str("</Types>");
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(ct.as_bytes())?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    if let Some(styles) = styles {
        writer.start_file("word/styles.xml", options)?;
        writer.write_all(styles.as_bytes())?;
    }
    if let Some(numbering) = numbering {
        writer.start_file("word/numbering.xml", options)?;
        writer.write_all(numbering.as_bytes())?;
    }
    Ok(writer.finish()?.into_inner())
}

fn package_with_extra_part(name: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#);
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file(name, options)?;
    writer.write_all(b"hostile")?;
    Ok(writer.finish()?.into_inner())
}

fn stored_package(document: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    Ok(writer.finish()?.into_inner())
}

fn package_with_entry_count(entries: usize) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body/></w:document>"#);
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    for index in 2..entries {
        writer.start_file(format!("custom/item-{index}.bin"), options)?;
    }
    Ok(writer.finish()?.into_inner())
}

fn resource_name(error: &DocsightError) -> Option<&str> {
    match error {
        DocsightError::ResourceLimit { resource, .. } => Some(resource),
        _ => None,
    }
}

fn parse_error(
    source: &DocumentSource,
    message: &'static str,
) -> Result<DocsightError, Box<dyn std::error::Error>> {
    match parse_docx(source) {
        Ok(_) => Err(message.into()),
        Err(error) => Ok(error),
    }
}

#[test]
fn preserves_zero_height_drawingml_lines_as_shapes() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape"><w:body><w:p><w:r><w:drawing><wp:anchor><wp:extent cx="5750560" cy="0"/><wp:docPr id="1" name="Horizontal line"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="5750560" cy="0"/></a:xfrm><a:prstGeom prst="line"><a:avLst/></a:prstGeom></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let shape = parsed
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Shape)
        .ok_or("missing line shape")?;
    let BlockContent::Shape(content) = &shape.content else {
        return Err("shape block has the wrong content".into());
    };
    assert_eq!(content.shape_type, "line");
    assert_eq!(content.label.as_deref(), Some("Horizontal line"));
    assert!(content.width_pt.is_some_and(|w| (w - 452.8).abs() < 0.1));
    assert_eq!(content.height_pt, Some(0.0));
    assert_eq!(content.stroke_argb, Some(0xff00_0000));
    assert_eq!(content.stroke_width_pt, Some(0.75));
    assert!(
        !parsed
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_SHAPE_VISUAL_OMITTED")
    );
    Ok(())
}

#[test]
fn projects_drawingml_basic_shapes_and_textboxes_and_omits_complex_shapes()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><w:body><w:p><w:r><mc:AlternateContent><mc:Choice Requires="wps"><w:drawing><wp:inline><wp:extent cx="1524000" cy="762000"/><wp:docPr id="1" name="Callout Box"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1524000" cy="762000"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val 25000"/></a:avLst></a:prstGeom><a:solidFill><a:srgbClr val="D9E8FB"/></a:solidFill><a:ln w="19050"><a:solidFill><a:srgbClr val="1B4F72"/></a:solidFill></a:ln></wps:spPr><wps:txbx><w:txbxContent><w:p><w:r><w:t>Summary inside box</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></mc:Choice><mc:Fallback><w:pict/></mc:Fallback></mc:AlternateContent></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="914400"/><wp:docPr id="2" name="Star Badge"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm><a:prstGeom prst="star5"><a:avLst/></a:prstGeom></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="3" name="Rotated Rect"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm rot="5400000"><a:off x="0" y="0"/><a:ext cx="914400" cy="457200"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let shapes: Vec<_> = parsed
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Shape)
        .collect();
    assert_eq!(shapes.len(), 3);

    let BlockContent::Shape(callout) = &shapes[0].content else {
        return Err("first shape content mismatch".into());
    };
    assert_eq!(callout.shape_type, "roundRect");
    assert_eq!(callout.width_pt, Some(120.0));
    assert_eq!(callout.height_pt, Some(60.0));
    assert_eq!(callout.fill_argb, Some(0xffd9_e8fb));
    assert_eq!(callout.stroke_argb, Some(0xff1b_4f72));
    assert_eq!(callout.stroke_width_pt, Some(1.5));
    assert_eq!(callout.corner_radius_pt, Some(15.0));
    assert_eq!(callout.blocks.len(), 1);
    assert_eq!(shapes[0].text(), "Summary inside box");
    assert!(!parsed.warnings.iter().any(|warning| {
        warning.code == "DOCX_SHAPE_VISUAL_OMITTED" && warning.object == Some(shapes[0].id)
    }));

    let BlockContent::Shape(star) = &shapes[1].content else {
        return Err("second shape content mismatch".into());
    };
    assert_eq!(star.shape_type, "star5");
    assert_eq!(star.width_pt, None);
    assert!(parsed.warnings.iter().any(|warning| {
        warning.code == "DOCX_SHAPE_VISUAL_OMITTED" && warning.object == Some(shapes[1].id)
    }));

    let BlockContent::Shape(rotated) = &shapes[2].content else {
        return Err("third shape content mismatch".into());
    };
    assert_eq!(rotated.shape_type, "rect");
    assert_eq!(rotated.width_pt, None);
    assert!(parsed.warnings.iter().any(|warning| {
        warning.code == "DOCX_SHAPE_VISUAL_OMITTED" && warning.object == Some(shapes[2].id)
    }));
    Ok(())
}

#[test]
fn drawingml_mce_fallback_empty_effect_alpha_flip_and_textbox_diagnostics()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape" xmlns:wpg="http://schemas.microsoft.com/office/word/2010/wordprocessingGroup" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><w:body><w:p><w:r><mc:AlternateContent><mc:Choice Requires="wpg"><w:t>Ignored Group Choice</w:t></mc:Choice><mc:Fallback><w:t>Preserved Fallback Text</w:t></mc:Fallback></mc:AlternateContent></w:r></w:p><w:p><w:r><mc:AlternateContent><mc:Choice Requires="wps_local" xmlns:wps_local="http://schemas.microsoft.com/office/word/2010/wordprocessingShape"/><mc:Fallback><w:t>Should Be Skipped After Empty Choice</w:t></mc:Fallback></mc:AlternateContent></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="1" name="Alpha Rect"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm rot="00"><a:off x="0" y="0"/><a:ext cx="914400" cy="457200"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="112233"><a:alpha val="50000"/></a:srgbClr></a:solidFill><a:ln w="0"><a:solidFill><a:srgbClr val="445566"/></a:solidFill></a:ln><a:effectLst/></wps:spPr><wps:txbx><w:txbxContent><w:p><w:r><w:t>Box Text</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Nested Table</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:txbxContent></wps:txbx></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="2" name="Flipped Rect"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm flipH="1"><a:off x="0" y="0"/><a:ext cx="914400" cy="457200"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    assert!(
        parsed
            .blocks
            .iter()
            .any(|b| b.kind == BlockKind::Paragraph && b.text().contains("Preserved Fallback Text"))
    );
    assert!(
        !parsed
            .blocks
            .iter()
            .any(|b| b.text().contains("Ignored Group Choice"))
    );
    assert!(
        !parsed
            .blocks
            .iter()
            .any(|b| b.text().contains("Should Be Skipped After Empty Choice"))
    );
    let shapes: Vec<_> = parsed
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Shape)
        .collect();
    assert_eq!(shapes.len(), 2);
    let BlockContent::Shape(alpha_rect) = &shapes[0].content else {
        return Err("first shape mismatch".into());
    };
    assert_eq!(alpha_rect.width_pt, Some(72.0));
    assert_eq!(alpha_rect.fill_argb, Some(0x8011_2233));
    assert_eq!(alpha_rect.stroke_width_pt, Some(0.0));
    assert!(parsed.warnings.iter().any(|w| {
        w.code == "DOCX_BODY_ELEMENT_UNSUPPORTED"
            && w.message.contains("tbl")
            && w.object == Some(shapes[0].id)
    }));
    let BlockContent::Shape(flipped) = &shapes[1].content else {
        return Err("second shape mismatch".into());
    };
    assert_eq!(flipped.width_pt, None);
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_SHAPE_VISUAL_OMITTED" && w.object == Some(shapes[1].id))
    );
    Ok(())
}

#[test]
fn rejects_dtd_and_entity_declarations() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<!DOCTYPE w:document [<!ENTITY external SYSTEM "file:///never-read">]><w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>&external;</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(stored_package(&document)?)?;
    let error = parse_error(&source, "DTD must be rejected")?;
    assert!(matches!(error, DocsightError::MalformedDocument { .. }));
    assert!(error.to_string().contains("DTD or entity declarations"));
    Ok(())
}

#[test]
fn rejects_excessive_xml_depth() -> Result<(), Box<dyn std::error::Error>> {
    let mut document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body>"#);
    document.push_str(&"<w:sdt>".repeat(63));
    document.push_str(&"</w:sdt>".repeat(63));
    document.push_str("</w:body></w:document>");
    let source = DocumentSource::from_bytes(stored_package(&document)?)?;
    let error = parse_error(&source, "deep XML must be rejected")?;
    assert_eq!(resource_name(&error), Some("XML element depth"));
    Ok(())
}

#[test]
fn parses_over_hundred_thousand_xml_elements_without_node_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="Body"><w:name w:val="Body"/></w:style></w:styles>"#
    );
    let paragraph_count = 3_000_usize;
    let runs_per_paragraph = 17_usize;
    let mut document = String::with_capacity(paragraph_count * runs_per_paragraph * 20);
    document.push_str(&format!(r#"<w:document xmlns:w="{W_NS}"><w:body>"#));
    for index in 0..paragraph_count {
        document.push_str(r#"<w:p><w:pPr><w:pStyle w:val="Body"/></w:pPr>"#);
        for run in 0..runs_per_paragraph {
            document.push_str(&format!(r#"<w:r><w:t>{index}:{run}</w:t></w:r>"#));
        }
        document.push_str("</w:p>");
    }
    document.push_str("</w:body></w:document>");
    let total_elements = 2 + paragraph_count * (3 + runs_per_paragraph * 2);
    assert!(total_elements > 100_000, "elements={total_elements}");
    assert!(document.len() < docsight_ooxml::MAX_XML_PART_BYTES as usize);
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), None)?)?;
    let parsed = parse_docx(&source)?;
    assert_eq!(parsed.blocks.len(), paragraph_count);
    assert_eq!(parsed.blocks[0].inline_runs.len(), runs_per_paragraph);
    Ok(())
}

#[test]
fn accepts_xml_resource_boundaries() -> Result<(), Box<dyn std::error::Error>> {
    let mut depth_document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body>"#);
    depth_document.push_str(&"<w:sdt>".repeat(62));
    depth_document.push_str(&"</w:sdt>".repeat(62));
    depth_document.push_str("</w:body></w:document>");
    let depth_source = DocumentSource::from_bytes(stored_package(&depth_document)?)?;
    parse_docx(&depth_source)?;

    let text = "x".repeat(1024 * 1024);
    let token_document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
    );
    let token_source = DocumentSource::from_bytes(stored_package(&token_document)?)?;
    parse_docx(&token_source)?;

    let mut node_document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body>"#);
    node_document.push_str(&"<!--x-->".repeat(65_533));
    node_document.push_str("</w:body></w:document>");
    let node_source = DocumentSource::from_bytes(stored_package(&node_document)?)?;
    parse_docx(&node_source)?;
    Ok(())
}

#[test]
fn rejects_excessive_xml_token_size() -> Result<(), Box<dyn std::error::Error>> {
    let oversized = "x".repeat(1024 * 1024 + 1);
    for body in [
        format!(r#"<w:p w:rsidR="{oversized}"/>"#),
        format!(r#"<w:{oversized}/>"#),
        format!(r#"<w:p><w:r><w:t>&{oversized};</w:t></w:r></w:p>"#),
    ] {
        let document =
            format!(r#"<w:document xmlns:w="{W_NS}"><w:body>{body}</w:body></w:document>"#);
        let source = DocumentSource::from_bytes(stored_package(&document)?)?;
        let error = parse_error(&source, "large structural XML token must be rejected")?;
        assert_eq!(resource_name(&error), Some("XML token bytes"));
    }
    Ok(())
}

#[test]
fn preserves_macro_and_ole_parts_as_inert_resources() -> Result<(), Box<dyn std::error::Error>> {
    for (path, code) in [
        ("word/vbaProject.bin", "DOCX_ACTIVE_CONTENT_INERT"),
        (
            "word/embeddings/oleObject1.bin",
            "DOCX_EMBEDDED_OBJECT_INERT",
        ),
    ] {
        let source = DocumentSource::from_bytes(package_with_extra_part(path)?)?;
        let document = parse_docx(&source)?;
        let resource = document
            .resources
            .iter()
            .find(|resource| resource.target == path)
            .ok_or("inert resource missing")?;
        assert_eq!(resource.kind, docsight_core::ResourceKind::EmbeddedObject);
        assert_eq!(resource.content_sha256.as_deref().map(str::len), Some(64));
        let warning = document
            .warnings
            .iter()
            .find(|warning| warning.code == code)
            .ok_or("inert-content warning missing")?;
        assert_eq!(warning.object.as_ref(), Some(&resource.id));
        assert!(warning.effect.contains("not executed"));
    }
    Ok(())
}

#[test]
fn parses_headings_lists_and_merged_tables() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
        <w:p><w:pPr><w:pStyle w:val="CustomHeading"/></w:pPr><w:r><w:t>Scope</w:t></w:r></w:p>
        <w:p><w:pPr><w:pStyle w:val="ListBullet"/></w:pPr><w:r><w:t>First</w:t></w:r></w:p>
        <w:tbl>
          <w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>Combined</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Nested</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:tc></w:tr>
          <w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge/></w:tcPr><w:p/></w:tc></w:tr>
        </w:tbl><w:sectPr/>
        </w:body></w:document>"#
    );
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
        <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style>
        <w:style w:type="paragraph" w:styleId="CustomHeading"><w:name w:val="custom"/><w:basedOn w:val="Heading1"/></w:style>
        <w:style w:type="paragraph" w:styleId="ListBullet"><w:name w:val="List Bullet"/><w:pPr><w:numPr><w:numId w:val="7"/></w:numPr></w:pPr></w:style>
        </w:styles>"#
    );
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W_NS}">
        <w:abstractNum w:abstractNumId="4"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum>
        <w:num w:numId="7"><w:abstractNumId w:val="4"/></w:num>
        </w:numbering>"#
    );
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), Some(&numbering))?)?;
    let parsed = parse_docx(&source)?;
    let headings: Vec<_> = parsed.headings().collect();
    assert_eq!(headings.len(), 1);
    assert_eq!(headings[0].1.level, 1);
    let list_items: Vec<_> = parsed.list_items().collect();
    assert_eq!(list_items.len(), 1);
    assert_eq!(list_items[0].1.format.as_deref(), Some("decimal"));
    let (_, table) = parsed.tables().next().ok_or("table missing")?;
    assert_eq!(table.rows, 2);
    assert_eq!(table.columns, 2);
    assert_eq!(table.cells.len(), 1);
    assert_eq!(table.cells[0].row_span, 2);
    assert_eq!(table.cells[0].column_span, 2);
    assert_eq!(table.cells[0].nested_tables().count(), 1);
    let (_, nested_table) = table.cells[0]
        .nested_tables()
        .next()
        .ok_or("nested table missing")?;
    assert_eq!(nested_table.cells[0].text, "Nested");
    assert_eq!(parsed.blocks[0].kind, BlockKind::Heading);
    assert_eq!(parsed.sections.len(), 1);
    Ok(())
}

#[test]
fn rejects_style_cycles() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:pStyle w:val="A"/></w:pPr><w:r><w:t>Cycle</w:t></w:r></w:p></w:body></w:document>"#
    );
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="A"><w:basedOn w:val="B"/></w:style><w:style w:type="paragraph" w:styleId="B"><w:basedOn w:val="A"/></w:style></w:styles>"#
    );
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), None)?)?;
    let error = parse_docx(&source);
    assert!(error.is_err());
    Ok(())
}

#[test]
fn excludes_deleted_text_and_keeps_insertions() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:del><w:r><w:delText>old</w:delText></w:r></w:del><w:ins><w:r><w:t>new</w:t></w:r></w:ins></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let text = parsed
        .paragraphs()
        .next()
        .ok_or("paragraph missing")?
        .1
        .text
        .as_str();
    assert_eq!(text, "new");
    Ok(())
}

#[test]
fn rejects_package_path_traversal() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(package_with_extra_part("../outside.xml")?)?;
    let error = parse_docx(&source);
    assert!(matches!(
        error,
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn rejects_excessive_compression_ratio() -> Result<(), Box<dyn std::error::Error>> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(b"<w:document>")?;
    writer.write_all(&vec![b'a'; 2 * 1024 * 1024])?;
    writer.write_all(b"</w:document>")?;
    let source = DocumentSource::from_bytes(writer.finish()?.into_inner())?;
    let error = parse_docx(&source);
    assert!(matches!(error, Err(DocsightError::ResourceLimit { .. })));
    Ok(())
}

#[test]
fn enforces_package_entry_limit_at_boundary() -> Result<(), Box<dyn std::error::Error>> {
    let accepted = DocumentSource::from_bytes(package_with_entry_count(2_048)?)?;
    parse_docx(&accepted)?;

    let beyond_default = DocumentSource::from_bytes(package_with_entry_count(2_049)?)?;
    parse_docx(&beyond_default)?;

    let budget = docsight_core::ResourceBudget {
        max_package_entries: Some(2_048),
        ..docsight_core::ResourceBudget::default()
    };
    let error = match docsight_ooxml::parse_docx_with_budget(&beyond_default, &budget) {
        Err(error) => error,
        Ok(_) => return Err("package entry limit must be enforced".into()),
    };
    assert_eq!(resource_name(&error), Some("package entry count"));
    Ok(())
}

fn package_full(
    document: &str,
    rels: Option<&str>,
    header: Option<&str>,
    footer: Option<&str>,
    footnotes: Option<&str>,
    endnotes: Option<&str>,
    comments: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/><Override PartName="/word/footnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml"/><Override PartName="/word/endnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml"/><Override PartName="/word/comments.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    if let Some(rels) = rels {
        writer.start_file("word/_rels/document.xml.rels", options)?;
        writer.write_all(rels.as_bytes())?;
    }
    if let Some(header) = header {
        writer.start_file("word/header1.xml", options)?;
        writer.write_all(header.as_bytes())?;
    }
    if let Some(footer) = footer {
        writer.start_file("word/footer1.xml", options)?;
        writer.write_all(footer.as_bytes())?;
    }
    if let Some(footnotes) = footnotes {
        writer.start_file("word/footnotes.xml", options)?;
        writer.write_all(footnotes.as_bytes())?;
    }
    if let Some(endnotes) = endnotes {
        writer.start_file("word/endnotes.xml", options)?;
        writer.write_all(endnotes.as_bytes())?;
    }
    if let Some(comments) = comments {
        writer.start_file("word/comments.xml", options)?;
        writer.write_all(comments.as_bytes())?;
    }
    writer.start_file("word/media/diagram.png", options)?;
    writer.write_all(b"fixture image bytes")?;
    Ok(writer.finish()?.into_inner())
}

#[test]
fn parses_figures_headers_footers_notes_links_and_comments()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
        <w:body>
          <w:p>
            <w:r><w:t>Check this link: </w:t></w:r>
            <w:hyperlink r:id="rIdLink"><w:r><w:t>Docsight Website</w:t></w:r></w:hyperlink>
          </w:p>
          <w:p>
            <w:r><w:t>Internal bookmark: </w:t></w:r>
            <w:hyperlink w:anchor="section2"><w:r><w:t>Jump to section 2</w:t></w:r></w:hyperlink>
          </w:p>
          <w:p>
            <w:r>
              <w:drawing>
                <wp:inline>
                  <wp:extent cx="1270000" cy="635000"/>
                  <wp:docPr id="1" name="Figure 1" descr="Architecture Diagram"/>
                  <a:graphic>
                    <a:graphicData>
                      <a:blip r:embed="rIdImg"/>
                    </a:graphicData>
                  </a:graphic>
                </wp:inline>
              </w:drawing>
            </w:r>
          </w:p>
          <w:p>
            <w:r><w:t>Normal text before edit.</w:t></w:r>
            <w:ins w:id="1" w:author="Author"><w:r><w:t> Inserted text.</w:t></w:r></w:ins>
            <w:del w:id="2" w:author="Author"><w:r><w:delText> Deleted text.</w:delText></w:r></w:del>
          </w:p>
          <w:sectPr>
            <w:headerReference r:id="rIdH" w:type="default"/>
            <w:footerReference r:id="rIdF" w:type="default"/>
            <w:pgSz w:w="12240" w:h="15840"/>
            <w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/>
          </w:sectPr>
        </w:body></w:document>"#
    );
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
      <Relationship Id="rIdH" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
      <Relationship Id="rIdF" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
      <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/diagram.png"/>
      <Relationship Id="rIdLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://docsight.dev" TargetMode="External"/>
    </Relationships>"#;
    let header = format!(
        r#"<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>Company Confidential</w:t></w:r></w:p></w:hdr>"#
    );
    let footer = format!(
        r#"<w:ftr xmlns:w="{W_NS}"><w:p><w:r><w:t>Page </w:t></w:r><w:fldSimple w:instr="PAGE"><w:r><w:t>1</w:t></w:r></w:fldSimple></w:p></w:ftr>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}">
          <w:footnote w:id="1"><w:p><w:r><w:t>First citation footnote</w:t></w:r></w:p></w:footnote>
        </w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}">
          <w:endnote w:id="1"><w:p><w:r><w:t>Endnote bibliographic reference</w:t></w:r></w:p></w:endnote>
        </w:endnotes>"#
    );
    let comments = format!(
        r#"<w:comments xmlns:w="{W_NS}">
          <w:comment w:id="1" w:author="Editor" w:date="2026-09-03T10:00:00Z">
            <w:p><w:r><w:t>Please verify numbers</w:t></w:r></w:p>
          </w:comment>
        </w:comments>"#
    );

    let bytes = package_full(
        &document,
        Some(rels),
        Some(&header),
        Some(&footer),
        Some(&footnotes),
        Some(&endnotes),
        Some(&comments),
    )?;
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;

    assert_eq!(doc.figures().count(), 1);
    let (_, fig) = doc.figures().next().ok_or("missing figure")?;
    assert_eq!(fig.alt_text.as_deref(), Some("Architecture Diagram"));
    assert_eq!(fig.width_pt, Some(100.0));
    assert_eq!(fig.height_pt, Some(50.0));
    assert_eq!(fig.resource_id.as_deref(), Some("rIdImg"));

    assert_eq!(doc.resources.len(), 1);
    assert_eq!(doc.resources[0].name, "rIdImg");
    assert_eq!(doc.resources[0].target, "word/media/diagram.png");
    assert_eq!(doc.resources[0].mime_type.as_deref(), Some("image/png"));
    assert_eq!(
        doc.resources[0].content_sha256.as_ref().map(String::len),
        Some(64)
    );

    assert_eq!(doc.links.len(), 2);
    assert_eq!(doc.links[0].text, "Docsight Website");
    assert_eq!(doc.links[0].target, "https://docsight.dev");
    assert!(doc.links[0].is_external);

    assert_eq!(doc.links[1].text, "Jump to section 2");
    assert_eq!(doc.links[1].target, "#section2");
    assert!(!doc.links[1].is_external);

    assert_eq!(doc.notes().count(), 2);
    assert_eq!(doc.comments.len(), 1);
    assert_eq!(doc.comments[0].author.as_deref(), Some("Editor"));
    assert_eq!(doc.comments[0].text, "Please verify numbers");

    assert_eq!(doc.tracked_changes.insertions, 1);
    assert_eq!(doc.tracked_changes.deletions, 1);

    assert_eq!(doc.sections.len(), 1);
    assert_eq!(
        doc.sections[0].header_text.as_deref(),
        Some("Company Confidential")
    );
    assert_eq!(doc.sections[0].footer_text.as_deref(), Some("Page [PAGE]"));

    Ok(())
}

#[test]
fn preserves_unknown_body_elements_as_opaque_blocks() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
        <w:p><w:r><w:t>Before</w:t></w:r></w:p>
        <w:bgPict><w:shapeId w:val="7"/></w:bgPict>
        <w:p><w:r><w:t>After</w:t></w:r></w:p>
        <w:sectPr/>
        </w:body></w:document>"#
    );
    let bytes = package(&document, None, None)?;
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;

    let unknown: Vec<_> = doc
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Unknown)
        .collect();
    assert_eq!(unknown.len(), 1);
    assert!(unknown[0].id.as_str().starts_with("unk_"));
    let docsight_core::BlockContent::Unknown(block) = &unknown[0].content else {
        unreachable!("expected unknown content");
    };
    assert_eq!(block.raw_tag, "bgPict");
    assert_eq!(block.details.as_deref(), Some("shapeId"));
    let diagnostic = doc
        .warnings
        .iter()
        .find(|warning| warning.code == "DOCX_BODY_ELEMENT_UNSUPPORTED")
        .ok_or("missing opaque element diagnostic")?;
    assert_eq!(diagnostic.object.as_ref(), Some(&unknown[0].id));

    Ok(())
}

#[test]
fn warns_when_section_is_defaulted_and_run_content_is_uninterpreted()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
        <w:p><w:r><w:t>Body</w:t></w:r><w:r><w:object w:dxaOrig="1"/></w:r></w:p>
        </w:body></w:document>"#
    );
    let bytes = package(&document, None, None)?;
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;

    assert!(
        doc.warnings
            .iter()
            .any(|warning| warning.code == "DOCX_SECTION_DEFAULTED")
    );
    let run_warning = doc
        .warnings
        .iter()
        .find(|warning| warning.code == "DOCX_RUN_ELEMENT_UNSUPPORTED")
        .ok_or("missing run element diagnostic")?;
    assert!(run_warning.message.contains("r/object"));

    Ok(())
}

#[test]
fn reads_table_grid_widths_and_header_rows() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
        <w:tbl>
          <w:tblGrid><w:gridCol w:w="2880"/><w:gridCol w:w="1440"/></w:tblGrid>
          <w:tr><w:tc><w:tcPr><w:tblHeader/></w:tcPr><w:p><w:r><w:t>Head</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>H2</w:t></w:r></w:p></w:tc></w:tr>
          <w:tr><w:tc><w:p><w:r><w:t>Body</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B2</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl>
        <w:sectPr/>
        </w:body></w:document>"#
    );
    let bytes = package(&document, None, None)?;
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;

    let (_, table) = doc.tables().next().ok_or("missing table")?;
    assert_eq!(table.header_rows, 1);
    let widths = table.column_widths_pt.as_ref().ok_or("missing widths")?;
    assert_eq!(widths.len(), 2);
    assert!((widths[0] - 144.0).abs() < 0.01, "{widths:?}");
    assert!((widths[1] - 72.0).abs() < 0.01, "{widths:?}");

    Ok(())
}

#[test]
fn header_without_reference_is_not_assigned() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
        <w:p><w:r><w:t>Body</w:t></w:r></w:p>
        <w:sectPr/>
        </w:body></w:document>"#
    );
    let header = format!(
        r#"<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>Orphan header</w:t></w:r></w:p></w:hdr>"#
    );
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/header1.xml", options)?;
    writer.write_all(header.as_bytes())?;
    let bytes = writer.finish()?.into_inner();

    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;
    assert_eq!(doc.sections[0].header_text, None);

    Ok(())
}

#[test]
fn resolves_package_absolute_image_targets() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><w:body>
        <w:p><w:r><w:drawing><a:graphic><a:graphicData><a:blip r:embed="rIdImg"/></a:graphicData></a:graphic></w:drawing></w:r></w:p>
        </w:body></w:document>"#
    );
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
      <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="/media/image.png"/>
    </Relationships>"#;
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    writer.start_file("media/image.png", options)?;
    writer.write_all(b"root image bytes")?;
    let bytes = writer.finish()?.into_inner();

    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;
    assert_eq!(doc.figures().count(), 1);
    assert_eq!(doc.resources.len(), 1);
    assert_eq!(doc.resources[0].target, "media/image.png");
    assert!(
        !doc.warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_UNRESOLVED")
    );
    Ok(())
}

#[test]
fn preserves_document_with_unresolved_image_as_warning() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><w:body>
        <w:p><w:r><w:t>Text survives</w:t></w:r></w:p>
        <w:p><w:r><w:drawing><a:graphic><a:graphicData><a:blip r:embed="rIdMissing"/></a:graphicData></a:graphic></w:drawing></w:r></w:p>
        </w:body></w:document>"#
    );
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
      <Relationship Id="rIdMissing" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/missing.png"/>
    </Relationships>"#;
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    let bytes = writer.finish()?.into_inner();

    let source = DocumentSource::from_bytes(bytes)?;
    let doc = parse_docx(&source)?;
    assert!(
        doc.paragraphs()
            .any(|(_, block)| block.text == "Text survives")
    );
    assert_eq!(doc.figures().count(), 1);
    assert!(
        doc.warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_UNRESOLVED")
    );
    Ok(())
}

fn package_with_properties(
    core: Option<&str>,
    app: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#);
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/><Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    if let Some(core) = core {
        writer.start_file("docProps/core.xml", options)?;
        writer.write_all(core.as_bytes())?;
    }
    if let Some(app) = app {
        writer.start_file("docProps/app.xml", options)?;
        writer.write_all(app.as_bytes())?;
    }
    Ok(writer.finish()?.into_inner())
}

#[test]
fn reads_package_core_and_extended_properties() -> Result<(), Box<dyn std::error::Error>> {
    let core = r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Quarterly Report</dc:title><dc:creator>Ada Lovelace</dc:creator><dc:subject>Revenue</dc:subject></cp:coreProperties>"#;
    let app = r#"<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties"><Application>Microsoft Office Word</Application></Properties>"#;
    let source = DocumentSource::from_bytes(package_with_properties(Some(core), Some(app))?)?;
    let document = parse_docx(&source)?;

    assert_eq!(document.metadata.title.as_deref(), Some("Quarterly Report"));
    assert_eq!(document.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(document.metadata.subject.as_deref(), Some("Revenue"));
    assert_eq!(
        document.metadata.producer.as_deref(),
        Some("Microsoft Office Word")
    );
    Ok(())
}

#[test]
fn reports_absent_package_properties_as_unknown() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(package_with_properties(None, None)?)?;
    let document = parse_docx(&source)?;

    assert_eq!(document.metadata.title, None);
    assert_eq!(document.metadata.author, None);
    assert_eq!(document.metadata.subject, None);
    assert_eq!(document.metadata.producer, None);
    Ok(())
}

#[test]
fn ignores_empty_package_property_elements() -> Result<(), Box<dyn std::error::Error>> {
    let core = r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>   </dc:title><dc:creator></dc:creator></cp:coreProperties>"#;
    let source = DocumentSource::from_bytes(package_with_properties(Some(core), None)?)?;
    let document = parse_docx(&source)?;

    assert_eq!(document.metadata.title, None);
    assert_eq!(document.metadata.author, None);
    Ok(())
}

#[test]
fn reads_direct_paragraph_alignment_spacing_and_indentation()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:jc w:val="center"/><w:spacing w:before="240" w:after="120" w:line="360" w:lineRule="auto"/><w:ind w:left="720" w:right="360" w:firstLine="180"/></w:pPr><w:r><w:t>Centered</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let format = &parsed.blocks[0].format;

    assert_eq!(format.alignment, Some(docsight_core::TextAlignment::Center));
    assert_eq!(format.space_before_pt, Some(12.0));
    assert_eq!(format.space_after_pt, Some(6.0));
    assert_eq!(format.line_spacing, Some(1.5));
    assert_eq!(format.indent_left_pt, Some(36.0));
    assert_eq!(format.indent_right_pt, Some(18.0));
    assert_eq!(format.indent_first_line_pt, Some(9.0));
    Ok(())
}

#[test]
fn reads_hanging_indentation_as_a_negative_first_line_offset()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr><w:r><w:t>Hanging</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;

    assert_eq!(parsed.blocks[0].format.indent_first_line_pt, Some(-18.0));
    Ok(())
}

#[test]
fn paragraph_formatting_follows_the_style_cascade() -> Result<(), Box<dyn std::error::Error>> {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="Base"><w:name w:val="Base"/><w:pPr><w:jc w:val="right"/><w:spacing w:after="200"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="Derived"><w:name w:val="Derived"/><w:basedOn w:val="Base"/><w:pPr><w:spacing w:before="100"/></w:pPr></w:style></w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:pStyle w:val="Derived"/></w:pPr><w:r><w:t>Inherited</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), None)?)?;
    let parsed = parse_docx(&source)?;
    let format = &parsed.blocks[0].format;

    assert_eq!(format.alignment, Some(docsight_core::TextAlignment::Right));
    assert_eq!(format.space_after_pt, Some(10.0));
    assert_eq!(format.space_before_pt, Some(5.0));
    Ok(())
}

#[test]
fn direct_paragraph_properties_win_over_the_style() -> Result<(), Box<dyn std::error::Error>> {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="Base"><w:name w:val="Base"/><w:pPr><w:jc w:val="right"/></w:pPr></w:style></w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:pStyle w:val="Base"/><w:jc w:val="center"/></w:pPr><w:r><w:t>Direct</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), None)?)?;
    let parsed = parse_docx(&source)?;

    assert_eq!(
        parsed.blocks[0].format.alignment,
        Some(docsight_core::TextAlignment::Center)
    );
    Ok(())
}

#[test]
fn rejects_non_numeric_paragraph_measurements() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:spacing w:after="wide"/></w:pPr><w:r><w:t>Broken</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;

    assert!(matches!(
        parse_docx(&source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn preserves_contextual_spacing_for_layout() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:contextualSpacing/></w:pPr><w:r><w:t>Tight</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;

    assert_eq!(parsed.blocks[0].format.contextual_spacing, Some(true));
    assert!(
        !parsed
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_CONTEXTUAL_SPACING_IGNORED")
    );
    Ok(())
}

fn package_with_image(name: &str, bytes: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"><wp:extent cx="1270000" cy="635000"/><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:blipFill><a:blip r:embed="rId9"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{name}"/></Relationships>"#
    );
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    writer.start_file(format!("word/media/{name}"), options)?;
    writer.write_all(bytes)?;
    Ok(writer.finish()?.into_inner())
}

#[test]
fn a_png_figure_is_not_reported_as_a_placeholder() -> Result<(), Box<dyn std::error::Error>> {
    let png = docsight_core::encode_png(2, 2, &[10_u8; 12])?;
    let source = DocumentSource::from_bytes(package_with_image("logo.png", &png)?)?;
    let parsed = parse_docx(&source)?;

    assert_eq!(parsed.figures().count(), 1);
    assert!(
        !parsed
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
    );
    Ok(())
}

#[test]
fn a_supported_jpeg_figure_is_not_reported_as_a_placeholder()
-> Result<(), Box<dyn std::error::Error>> {
    let jpeg = [
        0xFF_u8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46,
    ];
    let source = DocumentSource::from_bytes(package_with_image("photo.jpg", &jpeg)?)?;
    let parsed = parse_docx(&source)?;

    assert!(
        !parsed
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
    );
    Ok(())
}

fn spacing_document(after: &str) -> String {
    format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:spacing w:after="{after}"/></w:pPr><w:r><w:t>Body</w:t></w:r></w:p><w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440.0000000001" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr></w:body></w:document>"#
    )
}

#[test]
fn rounds_twips_written_as_near_integer_decimals_with_a_diagnostic()
-> Result<(), Box<dyn std::error::Error>> {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="Body"><w:pPr><w:ind w:left="719.9999999999999"/></w:pPr></w:style></w:styles>"#
    );
    let source = DocumentSource::from_bytes(package(
        &spacing_document("240.00000000000003"),
        Some(&styles),
        None,
    )?)?;
    let parsed = parse_docx(&source)?;

    assert_eq!(parsed.blocks[0].format.space_after_pt, Some(12.0));
    assert_eq!(parsed.sections[0].margin_top_pt, Some(72.0));
    let rounded: Vec<_> = parsed
        .warnings
        .iter()
        .filter(|warning| warning.code == "DOCX_MEASURE_ROUNDED")
        .collect();
    assert_eq!(rounded.len(), 1, "one diagnostic summarizes every rounding");
    assert!(rounded[0].message.starts_with("3 length measures"));

    let exact = DocumentSource::from_bytes(package(
        &spacing_document("240").replace("1440.0000000001", "1440"),
        None,
        None,
    )?)?;
    assert!(
        parse_docx(&exact)?
            .warnings
            .iter()
            .all(|warning| warning.code != "DOCX_MEASURE_ROUNDED")
    );
    Ok(())
}

#[test]
fn rejects_twips_that_are_not_whole_numbers() -> Result<(), Box<dyn std::error::Error>> {
    for value in [
        "240.5", "240.002", "1e2", "inf", "240.", ".5", "24 0", "0x10",
    ] {
        let source = DocumentSource::from_bytes(package(&spacing_document(value), None, None)?)?;
        match parse_docx(&source) {
            Err(DocsightError::MalformedDocument { message }) => assert_eq!(
                message, "paragraph spacing after must be an integer in twentieths of a point",
                "{value}"
            ),
            other => return Err(format!("{value} was accepted: {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn paragraph_tab_stops_do_not_become_text_characters() -> Result<(), Box<dyn std::error::Error>> {
    let xml = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:tabs><w:tab w:val="right" w:pos="720"/><w:tab w:val="clear" w:pos="1440"/></w:tabs></w:pPr><w:r><w:t>Sample</w:t><w:tab/><w:t>value</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&xml, None, None)?)?;
    let document = parse_docx(&source)?;
    let block = &document.blocks[0];
    assert_eq!(block.text(), "Sample\tvalue");
    assert_eq!(
        block
            .inline_runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>(),
        block.text()
    );
    Ok(())
}

fn adversarial_fixture(name: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/adversarial")
        .join(name);
    Ok(std::fs::read(path)?)
}

fn raw_zip(entries: &[(&str, Vec<u8>, u16, u32, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, method, crc, declared_uncompressed) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let comp_len = data.len() as u32;
        let name_len = name_bytes.len() as u16;
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&declared_uncompressed.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&comp_len.to_le_bytes());
        cd.extend_from_slice(&declared_uncompressed.to_le_bytes());
        cd.extend_from_slice(&name_len.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u32.to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[test]
fn rejects_spoofed_ratio_bomb_in_parse_and_inspect() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = adversarial_fixture("docx_spoofed_ratio_bomb.docx")?;
    let source = DocumentSource::from_bytes(bytes.clone())?;
    let parse_err = parse_error(&source, "spoofed ratio bomb must fail parsing")?;
    assert_eq!(resource_name(&parse_err), Some("package compression ratio"));
    let inspect_err = docsight_ooxml::inspect_opc_parts(&bytes);
    assert!(matches!(
        inspect_err,
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

#[test]
fn rejects_zero_compressed_non_empty_entry() -> Result<(), Box<dyn std::error::Error>> {
    let content_types = b"<Types/>".to_vec();
    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#)
        .into_bytes();
    let bytes = raw_zip(&[
        (
            "[Content_Types].xml",
            content_types.clone(),
            0,
            crc32(&content_types),
            content_types.len() as u32,
        ),
        (
            "word/document.xml",
            document.clone(),
            0,
            crc32(&document),
            document.len() as u32,
        ),
        ("word/media/empty.bin", Vec::new(), 0, 0, 10),
    ]);
    let source = DocumentSource::from_bytes(bytes.clone())?;
    let error = parse_error(&source, "zero compressed non-empty entry must fail")?;
    assert_eq!(resource_name(&error), Some("package compression ratio"));
    assert!(matches!(
        docsight_ooxml::read_media_part(&bytes, "word/media/empty.bin"),
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

#[test]
fn rejects_case_collision_and_combining_and_encoded_paths() -> Result<(), Box<dyn std::error::Error>>
{
    let case_bytes = adversarial_fixture("docx_case_collision.docx")?;
    let case_source = DocumentSource::from_bytes(case_bytes.clone())?;
    assert!(matches!(
        parse_docx(&case_source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    assert!(matches!(
        docsight_ooxml::inspect_opc_parts(&case_bytes),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let enc_bytes = adversarial_fixture("docx_encoded_traversal.docx")?;
    let enc_source = DocumentSource::from_bytes(enc_bytes.clone())?;
    assert!(matches!(
        parse_docx(&enc_source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    assert!(matches!(
        docsight_ooxml::inspect_opc_parts(&enc_bytes),
        Err(DocsightError::MalformedDocument { .. })
    ));

    for bad_name in [
        "word/%2e%2e/secret.xml",
        "word/%2E%2E/secret.xml",
        "word/sub%2fsecret.xml",
        "word/sub%5csecret.xml",
        "word/%252f/secret.xml",
        "word/%255c/secret.xml",
        "word/a\x00b.xml",
        "word/a\x01b.xml",
        "word/a\x7fb.xml",
        "word/cafe\u{0301}.xml",
        "word/a\u{200b}b.xml",
    ] {
        let bytes = package_with_extra_part(bad_name)?;
        let source = DocumentSource::from_bytes(bytes.clone())?;
        assert!(
            matches!(
                parse_docx(&source),
                Err(DocsightError::MalformedDocument { .. })
            ),
            "expected parse rejection for {bad_name:?}"
        );
        assert!(
            matches!(
                docsight_ooxml::read_media_part(&bytes, bad_name),
                Err(DocsightError::MalformedDocument { .. })
            ),
            "expected media rejection for {bad_name:?}"
        );
    }

    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#);
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/strasse.xml", options)?;
    writer.write_all(b"a")?;
    writer.start_file("word/stra\u{1e9e}e.xml", options)?;
    writer.write_all(b"b")?;
    let sharp_s = DocumentSource::from_bytes(writer.finish()?.into_inner())?;
    assert!(matches!(
        parse_docx(&sharp_s),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn rejects_xml_declaration_and_allows_comment_or_cdata_mentions()
-> Result<(), Box<dyn std::error::Error>> {
    let xxe_bytes = adversarial_fixture("docx_xxe_declaration.docx")?;
    let xxe_source = DocumentSource::from_bytes(xxe_bytes)?;
    let xxe_error = parse_error(&xxe_source, "real DTD declaration must fail")?;
    assert!(matches!(xxe_error, DocsightError::MalformedDocument { .. }));
    assert!(xxe_error.to_string().contains("DTD or entity declarations"));

    let comment_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><!-- generic note mentioning <!ENTITY sample> and <!DOCTYPE xml> --><w:body><w:p><w:r><w:t>Allowed</w:t></w:r></w:p></w:body></w:document>"#
    );
    let comment_source = DocumentSource::from_bytes(stored_package(&comment_doc)?)?;
    let comment_parsed = parse_docx(&comment_source)?;
    assert_eq!(comment_parsed.blocks[0].text(), "Allowed");

    let cdata_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t><![CDATA[<!ENTITY sample> <!DOCTYPE xml>]]></w:t></w:r></w:p></w:body></w:document>"#
    );
    let cdata_source = DocumentSource::from_bytes(stored_package(&cdata_doc)?)?;
    let cdata_parsed = parse_docx(&cdata_source)?;
    assert_eq!(
        cdata_parsed.blocks[0].text(),
        "<!ENTITY sample> <!DOCTYPE xml>"
    );
    Ok(())
}

#[test]
fn allows_percent_encoded_space_in_package_part_and_returns_sha256()
-> Result<(), Box<dyn std::error::Error>> {
    let bytes = package_with_extra_part("word/media/sample%20item.bin")?;
    let parts = docsight_ooxml::inspect_opc_parts(&bytes)?;
    let entry = parts
        .get("word/media/sample%20item.bin")
        .ok_or("missing part digest")?;
    assert_eq!(entry.size_bytes, b"hostile".len() as u64);
    assert_eq!(entry.sha256.len(), 64);
    Ok(())
}

#[test]
fn rejects_spoofed_sub_ratio_uncompressed_size_mismatch() -> Result<(), Box<dyn std::error::Error>>
{
    let content_types = b"<Types/>".to_vec();
    let document = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#)
        .into_bytes();
    let real_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:body></w:document>"#,
        "x".repeat(400)
    )
    .into_bytes();
    let encoder =
        zip::write::SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut temp_zip = ZipWriter::new(Cursor::new(Vec::new()));
    temp_zip.start_file("word/document.xml", encoder)?;
    temp_zip.write_all(&real_doc)?;
    let archive_bytes = temp_zip.finish()?.into_inner();
    let lfh_name_len = u16::from_le_bytes([archive_bytes[26], archive_bytes[27]]) as usize;
    let lfh_extra_len = u16::from_le_bytes([archive_bytes[28], archive_bytes[29]]) as usize;
    let lfh_comp_len = u32::from_le_bytes([
        archive_bytes[18],
        archive_bytes[19],
        archive_bytes[20],
        archive_bytes[21],
    ]) as usize;
    let data_start = 30 + lfh_name_len + lfh_extra_len;
    let compressed_doc = archive_bytes[data_start..data_start + lfh_comp_len].to_vec();
    let spoofed = raw_zip(&[
        (
            "[Content_Types].xml",
            content_types.clone(),
            0,
            crc32(&content_types),
            content_types.len() as u32,
        ),
        (
            "word/document.xml",
            compressed_doc,
            8,
            crc32(&real_doc),
            document.len() as u32,
        ),
    ]);
    let source = DocumentSource::from_bytes(spoofed.clone())?;
    assert!(matches!(
        parse_docx(&source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    assert!(matches!(
        docsight_ooxml::inspect_opc_parts(&spoofed),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn preserves_table_cell_paragraph_diagnostic_with_remapped_object_id()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/adversarial/docx_table_cell_unknown_element.docx");
    let source = DocumentSource::open(&fixture)?;
    let doc = parse_docx(&source)?;
    let (_, table) = doc.tables().next().ok_or("missing table")?;
    let cell_paragraph = table
        .cells
        .first()
        .and_then(|cell| cell.blocks.first())
        .ok_or("missing cell paragraph")?;
    let warning = doc
        .warnings
        .iter()
        .find(|entry| entry.code == "DOCX_RUN_ELEMENT_UNSUPPORTED")
        .ok_or("missing DOCX_RUN_ELEMENT_UNSUPPORTED")?;
    assert!(warning.message.contains("r/object"), "{}", warning.message);
    assert_eq!(warning.object.as_ref(), Some(&cell_paragraph.id));
    Ok(())
}

struct MultiImagePackage {
    bytes: Vec<u8>,
    pngs: Vec<Vec<u8>>,
}

fn multi_image_package(
    include_missing_rel: bool,
) -> Result<MultiImagePackage, Box<dyn std::error::Error>> {
    const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const WP_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
    const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
    const PIC_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";

    let mut pngs = Vec::new();
    let mut drawings = String::new();
    let mut rels = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    for index in 1..=5_u8 {
        let png = docsight_core::encode_png(1, 1, &[index * 40, 20, 200])?;
        pngs.push(png);
        rels.push_str(&format!(
            r#"<Relationship Id="rIdImg{index}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img{index}.png"/>"#
        ));
        drawings.push_str(&format!(
            r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="{index}" descr="Diagram {index}"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg{index}"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#
        ));
    }
    if include_missing_rel {
        rels.push_str(
            r#"<Relationship Id="rIdMissing" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/absent.png"/>"#,
        );
        drawings.push_str(
            r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="9" descr="Absent"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdMissing"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#,
        );
    }
    rels.push_str(
        r#"<Relationship Id="rIdLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.org/docs" TargetMode="External"/></Relationships>"#,
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:wp="{WP_NS}" xmlns:a="{A_NS}" xmlns:pic="{PIC_NS}"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Overview</w:t></w:r></w:p><w:p><w:hyperlink r:id="rIdLink"><w:r><w:t>Reference</w:t></w:r></w:hyperlink></w:p><w:tbl><w:tblGrid><w:gridCol w:w="2000"/><w:gridCol w:w="2000"/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc></w:tr></w:tbl>{drawings}<w:sectPr><w:pgSz w:w="12240" w:h="15840"/></w:sectPr></w:body></w:document>"#
    );
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style></w:styles>"#
    );
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/styles.xml", options)?;
    writer.write_all(styles.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    for (index, png) in pngs.iter().enumerate() {
        writer.start_file(format!("word/media/img{}.png", index + 1), options)?;
        writer.write_all(png)?;
    }
    writer.start_file("word/embeddings/object.bin", options)?;
    writer.write_all(b"inert-object")?;
    writer.start_file("word/vbaProject.bin", options)?;
    writer.write_all(b"inert-macro")?;
    Ok(MultiImagePackage {
        bytes: writer.finish()?.into_inner(),
        pngs,
    })
}

#[test]
fn single_archive_open_serves_xml_and_media_under_all_policies()
-> Result<(), Box<dyn std::error::Error>> {
    let MultiImagePackage { bytes, pngs } = multi_image_package(false)?;
    assert!(bytes.len() < 4096, "fixture size {} bytes", bytes.len());
    let source = DocumentSource::from_bytes(bytes.clone())?;
    let full_doc = parse_docx(&source)?;

    let mut archive = docsight_ooxml::DocxArchive::open(&bytes)?;
    let loaded = docsight_ooxml::parse_docx_from_archive(
        &source,
        &mut archive,
        docsight_ooxml::MediaPolicy::HashAndLoad,
    )?;
    assert_eq!(loaded.resources, full_doc.resources);
    assert_eq!(archive.stats().preflight_count, 1);
    assert_eq!(archive.stats().archive_open_count, 1);
    assert_eq!(archive.stats().media_hashed_count, 5);
    assert_eq!(archive.stats().media_decompressed_count, 5);
    for (index, expected) in pngs.iter().enumerate() {
        let name = format!("word/media/img{}.png", index + 1);
        let actual = archive.read_media_part(&name)?.ok_or("missing media")?;
        assert_eq!(&actual, expected);
    }
    assert_eq!(archive.stats().preflight_count, 1);
    assert_eq!(archive.stats().archive_open_count, 1);
    assert_eq!(archive.stats().media_decompressed_count, 10);

    let mut skip_archive = docsight_ooxml::DocxArchive::open(&bytes)?;
    let skipped = docsight_ooxml::parse_docx_from_archive(
        &source,
        &mut skip_archive,
        docsight_ooxml::MediaPolicy::Skip,
    )?;
    assert_eq!(skip_archive.stats().preflight_count, 1);
    assert_eq!(skip_archive.stats().archive_open_count, 1);
    assert_eq!(skip_archive.stats().media_decompressed_count, 0);
    assert_eq!(skip_archive.stats().media_hashed_count, 0);
    assert_eq!(skip_archive.stats().media_inflated_bytes, 0);
    assert_eq!(skipped.headings().count(), 1);
    assert_eq!(skipped.tables().count(), 1);
    assert_eq!(skipped.links.len(), 1);
    assert_eq!(skipped.figures().count(), 5);
    assert!(
        skipped
            .resources
            .iter()
            .filter(|res| res.kind == docsight_core::ResourceKind::Image)
            .all(|res| res.content_sha256.is_none())
    );
    assert!(
        skipped
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_EMBEDDED_OBJECT_INERT")
    );
    assert!(
        skipped
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_ACTIVE_CONTENT_INERT")
    );
    assert!(
        !skipped
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_UNRESOLVED")
    );

    let mut meta_archive = docsight_ooxml::DocxArchive::open(&bytes)?;
    let media_handles =
        meta_archive.read_media_handles(docsight_ooxml::MediaPolicy::MetadataOnly)?;
    assert_eq!(meta_archive.stats().preflight_count, 1);
    assert_eq!(meta_archive.stats().archive_open_count, 1);
    assert_eq!(meta_archive.stats().media_decompressed_count, 0);
    assert_eq!(meta_archive.stats().media_hashed_count, 0);
    assert_eq!(meta_archive.stats().media_inflated_bytes, 0);
    assert_eq!(media_handles.len(), 5);
    for (index, png) in pngs.iter().enumerate() {
        let path = format!("word/media/img{}.png", index + 1);
        let entry = media_handles.get(&path).ok_or("missing media handle")?;
        assert_eq!(entry.format, "png");
        assert_eq!(entry.declared_size_bytes, png.len() as u64);
        assert!(entry.sha256.is_none());
        let mut reader = meta_archive
            .open_media_handle(entry)?
            .ok_or("missing media reader")?;
        let mut handle_bytes = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut handle_bytes)?;
        reader.finish()?;
        assert_eq!(handle_bytes, *png);
    }

    let MultiImagePackage {
        bytes: missing_bytes,
        ..
    } = multi_image_package(true)?;
    let missing_source = DocumentSource::from_bytes(missing_bytes)?;
    for policy in [
        docsight_ooxml::MediaPolicy::Skip,
        docsight_ooxml::MediaPolicy::MetadataOnly,
        docsight_ooxml::MediaPolicy::HashAndLoad,
    ] {
        let parsed = docsight_ooxml::parse_docx_with_media_policy(&missing_source, policy)?;
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.code == "DOCX_IMAGE_UNRESOLVED"),
            "missing warning for {policy:?}"
        );
    }
    Ok(())
}

#[test]
fn child_line_spacing_rule_overrides_inherited_based_on() -> Result<(), Box<dyn std::error::Error>>
{
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="paragraph" w:styleId="Base">
            <w:pPr><w:spacing w:line="360" w:lineRule="auto"/></w:pPr>
          </w:style>
          <w:style w:type="paragraph" w:styleId="ExactChild">
            <w:basedOn w:val="Base"/>
            <w:pPr><w:spacing w:line="280" w:lineRule="exact"/></w:pPr>
          </w:style>
        </w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:pPr><w:pStyle w:val="ExactChild"/></w:pPr><w:r><w:t>Exact</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ExactChild"/><w:spacing w:line="240" w:lineRule="auto"/></w:pPr><w:r><w:t>Auto</w:t></w:r></w:p>
        </w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, Some(&styles), None)?)?;
    let parsed = parse_docx(&source)?;
    let exact = &parsed.blocks[0].format;
    assert_eq!(exact.line_height_pt, Some(14.0));
    assert!(exact.exact_line_height);
    assert_eq!(exact.line_spacing, None);
    let auto = &parsed.blocks[1].format;
    assert_eq!(auto.line_height_pt, None);
    assert!(!auto.exact_line_height);
    assert_eq!(auto.line_spacing, Some(1.0));
    Ok(())
}

#[test]
fn merged_edge_cells_receive_outer_borders() -> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:tbl>
          <w:tblPr><w:tblBorders>
            <w:top w:val="single" w:sz="16" w:color="000000"/>
            <w:right w:val="single" w:sz="16" w:color="000000"/>
            <w:bottom w:val="single" w:sz="16" w:color="000000"/>
            <w:left w:val="single" w:sz="16" w:color="000000"/>
            <w:insideH w:val="single" w:sz="4" w:color="000000"/>
            <w:insideV w:val="single" w:sz="4" w:color="000000"/>
          </w:tblBorders></w:tblPr>
          <w:tr>
            <w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Wide</w:t></w:r></w:p></w:tc>
          </w:tr>
          <w:tr>
            <w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>Tall</w:t></w:r></w:p></w:tc>
            <w:tc><w:p><w:r><w:t>Top</w:t></w:r></w:p></w:tc>
          </w:tr>
          <w:tr>
            <w:tc><w:tcPr><w:vMerge w:val="continue"/></w:tcPr><w:p/></w:tc>
            <w:tc><w:p><w:r><w:t>Bottom</w:t></w:r></w:p></w:tc>
          </w:tr>
        </w:tbl></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let (_, table) = parsed.tables().next().ok_or("table missing")?;
    let wide = table
        .cells
        .iter()
        .find(|cell| cell.row == 0 && cell.column == 0)
        .ok_or("wide cell missing")?;
    assert_eq!(wide.format.borders[1].map(|b| b.width_pt), Some(2.0));
    let tall = table
        .cells
        .iter()
        .find(|cell| cell.row == 1 && cell.column == 0)
        .ok_or("tall cell missing")?;
    assert_eq!(tall.format.borders[2].map(|b| b.width_pt), Some(2.0));
    assert_eq!(tall.format.borders[1].map(|b| b.width_pt), Some(0.5));
    Ok(())
}

#[test]
fn footnote_and_endnote_with_same_id_anchor_separately() -> Result<(), Box<dyn std::error::Error>> {
    let r_ns = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:r><w:t>First</w:t></w:r><w:r><w:footnoteReference w:id="1"/></w:r></w:p>
          <w:p><w:r><w:t>Second</w:t></w:r><w:r><w:endnoteReference w:id="1"/></w:r></w:p>
        </w:body></w:document>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
          <Relationship Id="rF" Type="{r_ns}/footnotes" Target="footnotes.xml"/>
          <Relationship Id="rE" Type="{r_ns}/endnotes" Target="endnotes.xml"/>
        </Relationships>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}"><w:footnote w:id="1"><w:p><w:r><w:t>FN one</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}"><w:endnote w:id="1"><w:p><w:r><w:t>EN one</w:t></w:r></w:p></w:endnote></w:endnotes>"#
    );
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    for (name, content) in [
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/footnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml"/><Override PartName="/word/endnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml"/></Types>"#,
        ),
        ("word/document.xml", &document),
        ("word/_rels/document.xml.rels", &rels),
        ("word/footnotes.xml", &footnotes),
        ("word/endnotes.xml", &endnotes),
    ] {
        writer.start_file(name, options)?;
        writer.write_all(content.as_bytes())?;
    }
    let source = DocumentSource::from_bytes(writer.finish()?.into_inner())?;
    let parsed = parse_docx(&source)?;
    let mut fn_anchor = None;
    let mut en_anchor = None;
    for block in &parsed.blocks {
        if let BlockContent::Note(note) = &block.content {
            match note.kind {
                docsight_core::NoteKind::Footnote => fn_anchor = note.anchor_path.clone(),
                docsight_core::NoteKind::Endnote => en_anchor = note.anchor_path.clone(),
            }
        }
    }
    assert_eq!(fn_anchor.as_deref(), Some("/word/document.xml::body/p[1]"));
    assert_eq!(en_anchor.as_deref(), Some("/word/document.xml::body/p[2]"));
    Ok(())
}

#[test]
fn simple_field_matches_exact_keyword_and_syncs_runs_with_hyphens()
-> Result<(), Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p>
          <w:r><w:t>A</w:t><w:noBreakHyphen/><w:t>B</w:t><w:softHyphen/><w:t>C </w:t></w:r>
          <w:fldSimple w:instr=" NUMPAGES "><w:r><w:t>5</w:t></w:r></w:fldSimple>
          <w:r><w:t> </w:t></w:r>
          <w:fldSimple w:instr="SECTIONPAGES"><w:r><w:t>2</w:t></w:r></w:fldSimple>
          <w:r><w:t> </w:t></w:r>
          <w:fldSimple w:instr="PAGE"><w:r><w:t>1</w:t></w:r></w:fldSimple>
          <w:r><w:t> </w:t></w:r>
          <w:fldSimple w:instr="PAGEREF ref1"><w:r><w:t>9</w:t></w:r></w:fldSimple>
        </w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let block = &parsed.blocks[0];
    let text = block.text();
    assert_eq!(
        text,
        "A\u{2011}B\u{00AD}C [NUMPAGES] [SECTIONPAGES] [PAGE] 9"
    );
    let runs_text: String = block
        .inline_runs
        .iter()
        .map(|run| run.text.as_str())
        .collect();
    assert_eq!(runs_text, text);
    Ok(())
}

#[test]
fn style_inheritance_cycle_and_depth_limit_fail_explicitly()
-> Result<(), Box<dyn std::error::Error>> {
    let cycle_styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="paragraph" w:styleId="A"><w:basedOn w:val="B"/></w:style>
          <w:style w:type="paragraph" w:styleId="B"><w:basedOn w:val="A"/></w:style>
        </w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:pPr><w:pStyle w:val="A"/></w:pPr><w:r><w:t>Loop</w:t></w:r></w:p>
        </w:body></w:document>"#
    );
    let cycle_source = DocumentSource::from_bytes(package(&document, Some(&cycle_styles), None)?)?;
    assert!(matches!(
        parse_docx(&cycle_source),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let mut deep_entries = String::new();
    for index in 0..65 {
        if index == 0 {
            deep_entries.push_str(r#"<w:style w:type="paragraph" w:styleId="S0"/>"#);
        } else {
            deep_entries.push_str(&format!(
                r#"<w:style w:type="paragraph" w:styleId="S{index}"><w:basedOn w:val="S{}"/></w:style>"#,
                index - 1
            ));
        }
    }
    let deep_styles = format!(r#"<w:styles xmlns:w="{W_NS}">{deep_entries}</w:styles>"#);
    let deep_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:pPr><w:pStyle w:val="S64"/></w:pPr><w:r><w:t>Deep</w:t></w:r></w:p>
        </w:body></w:document>"#
    );
    let deep_source = DocumentSource::from_bytes(package(&deep_doc, Some(&deep_styles), None)?)?;
    assert!(matches!(
        parse_docx(&deep_source),
        Err(DocsightError::ResourceLimit { resource, limit })
            if resource == "style inheritance depth" && limit == 64
    ));
    Ok(())
}

#[test]
fn rejects_invalid_run_color_lengths_and_prefixes() -> Result<(), Box<dyn std::error::Error>> {
    for invalid in ["FFF", "FF00FF00", "+12345"] {
        let document = format!(
            r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:rPr><w:color w:val="{invalid}"/></w:rPr><w:t>Bad</w:t></w:r></w:p></w:body></w:document>"#
        );
        let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
        assert!(
            matches!(
                parse_docx(&source),
                Err(DocsightError::MalformedDocument { .. })
            ),
            "expected invalid color {invalid} to fail"
        );
    }
    let valid_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:rPr><w:color w:val="1a2B3c"/></w:rPr><w:t>Good</w:t></w:r></w:p></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&valid_doc, None, None)?)?;
    let parsed = parse_docx(&source)?;
    assert_eq!(
        parsed.blocks[0].inline_runs[0].format.color_argb,
        Some(0xFF1A2B3C)
    );
    Ok(())
}

#[test]
fn cell_tbl_header_honors_false_values() -> Result<(), Box<dyn std::error::Error>> {
    for value in ["0", "false", "off"] {
        let document = format!(
            r#"<w:document xmlns:w="{W_NS}"><w:body><w:tbl>
              <w:tr><w:tc><w:tcPr><w:tblHeader w:val="{value}"/></w:tcPr><w:p><w:r><w:t>H</w:t></w:r></w:p></w:tc></w:tr>
            </w:tbl></w:body></w:document>"#
        );
        let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
        let parsed = parse_docx(&source)?;
        let (_, table) = parsed.tables().next().ok_or("table missing")?;
        assert_eq!(table.header_rows, 0, "tblHeader={value}");
    }
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:tbl>
          <w:tr><w:tc><w:tcPr><w:tblHeader w:val="1"/></w:tcPr><w:p><w:r><w:t>H</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl></w:body></w:document>"#
    );
    let source = DocumentSource::from_bytes(package(&document, None, None)?)?;
    let parsed = parse_docx(&source)?;
    let (_, table) = parsed.tables().next().ok_or("table missing")?;
    assert_eq!(table.header_rows, 1);
    Ok(())
}

fn deflate_raw_entry(raw: &[u8]) -> Result<(Vec<u8>, u32), Box<dyn std::error::Error>> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer.start_file(
            "x",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        writer.write_all(raw)?;
        writer.finish()?;
    }
    let zip_bytes = cursor.into_inner();
    let crc = u32::from_le_bytes([zip_bytes[14], zip_bytes[15], zip_bytes[16], zip_bytes[17]]);
    let comp_len =
        u32::from_le_bytes([zip_bytes[18], zip_bytes[19], zip_bytes[20], zip_bytes[21]]) as usize;
    let name_len = u16::from_le_bytes([zip_bytes[26], zip_bytes[27]]) as usize;
    let extra_len = u16::from_le_bytes([zip_bytes[28], zip_bytes[29]]) as usize;
    let start = 30 + name_len + extra_len;
    Ok((zip_bytes[start..start + comp_len].to_vec(), crc))
}

#[derive(Default)]
struct Zip64TestOptions {
    truncate_eocd64: bool,
    mismatch_local_size: bool,
    multi_disk: bool,
    omit_cd_extra: bool,
    spoof_local_uncompressed: Option<u64>,
}

fn build_zip64_docx_bytes(
    entries: &[(&str, &[u8])],
    options: &Zip64TestOptions,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (index, (name, raw)) in entries.iter().enumerate() {
        let (compressed, crc) = deflate_raw_entry(raw)?;
        let local_offset = out.len() as u64;
        let uncompressed_len = raw.len() as u64;
        let compressed_len = compressed.len() as u64;
        let local_uncompressed_extra = options
            .spoof_local_uncompressed
            .filter(|_| index == 0)
            .unwrap_or(if options.mismatch_local_size && index == 0 {
                uncompressed_len + 7
            } else {
                uncompressed_len
            });

        let mut local_extra = Vec::new();
        local_extra.extend_from_slice(&0x0001_u16.to_le_bytes());
        local_extra.extend_from_slice(&16_u16.to_le_bytes());
        local_extra.extend_from_slice(&local_uncompressed_extra.to_le_bytes());
        local_extra.extend_from_slice(&compressed_len.to_le_bytes());

        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&8_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(local_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&local_extra);
        out.extend_from_slice(&compressed);

        let mut cd_extra = Vec::new();
        if !(options.omit_cd_extra && index == 0) {
            cd_extra.extend_from_slice(&0x0001_u16.to_le_bytes());
            cd_extra.extend_from_slice(&24_u16.to_le_bytes());
            cd_extra.extend_from_slice(&uncompressed_len.to_le_bytes());
            cd_extra.extend_from_slice(&compressed_len.to_le_bytes());
            cd_extra.extend_from_slice(&local_offset.to_le_bytes());
        }

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&45_u16.to_le_bytes());
        central.extend_from_slice(&45_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&8_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&u32::MAX.to_le_bytes());
        central.extend_from_slice(&u32::MAX.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&(cd_extra.len() as u16).to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&u32::MAX.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
        central.extend_from_slice(&cd_extra);
    }

    let cd_offset = out.len() as u64;
    let cd_size = central.len() as u64;
    out.extend_from_slice(&central);

    let eocd64_offset = out.len() as u64;
    let total_entries = entries.len() as u64;
    let disk = u32::from(options.multi_disk);
    let total_disks = if options.multi_disk { 2_u32 } else { 1_u32 };

    let mut eocd64 = Vec::new();
    eocd64.extend_from_slice(b"PK\x06\x06");
    eocd64.extend_from_slice(&44_u64.to_le_bytes());
    eocd64.extend_from_slice(&45_u16.to_le_bytes());
    eocd64.extend_from_slice(&45_u16.to_le_bytes());
    eocd64.extend_from_slice(&disk.to_le_bytes());
    eocd64.extend_from_slice(&0_u32.to_le_bytes());
    eocd64.extend_from_slice(&total_entries.to_le_bytes());
    eocd64.extend_from_slice(&total_entries.to_le_bytes());
    eocd64.extend_from_slice(&cd_size.to_le_bytes());
    eocd64.extend_from_slice(&cd_offset.to_le_bytes());
    if options.truncate_eocd64 {
        eocd64.truncate(20);
    }
    out.extend_from_slice(&eocd64);

    out.extend_from_slice(b"PK\x06\x07");
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&eocd64_offset.to_le_bytes());
    out.extend_from_slice(&total_disks.to_le_bytes());

    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    Ok(out)
}

#[test]
fn valid_zip64_docx_parses_and_inspects_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    let content_types = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>ZIP64 valid body</w:t></w:r></w:p></w:body></w:document>"#
    );
    let entries: [(&str, &[u8]); 3] = [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("word/document.xml", document.as_bytes()),
    ];
    let bytes = build_zip64_docx_bytes(&entries, &Zip64TestOptions::default())?;
    let source = DocumentSource::from_bytes(bytes.clone())?;
    let parsed = parse_docx(&source)?;
    assert_eq!(parsed.blocks.len(), 1);
    assert_eq!(parsed.blocks[0].text(), "ZIP64 valid body");

    let parts = docsight_ooxml::inspect_opc_parts(&bytes)?;
    assert_eq!(parts.len(), 3);
    assert!(parts.contains_key("word/document.xml"));

    let tight_budget = docsight_core::ResourceBudget {
        max_package_entries: Some(2),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(matches!(
        docsight_ooxml::parse_docx_with_budget(&source, &tight_budget),
        Err(DocsightError::ResourceLimit { resource, limit: 2 })
            if resource == "package entry count"
    ));

    let tight_xml = docsight_core::ResourceBudget {
        max_xml_part_bytes: Some(16),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(matches!(
        docsight_ooxml::parse_docx_with_budget(&source, &tight_xml),
        Err(DocsightError::ResourceLimit { resource, limit: 16 })
            if resource == "XML part size"
    ));
    Ok(())
}

#[test]
fn adversarial_zip64_archives_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
    let content_types = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>Body</w:t></w:r></w:p></w:body></w:document>"#
    );
    let entries: [(&str, &[u8]); 3] = [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("word/document.xml", document.as_bytes()),
    ];

    for (label, options) in [
        (
            "truncated eocd64",
            Zip64TestOptions {
                truncate_eocd64: true,
                ..Zip64TestOptions::default()
            },
        ),
        (
            "mismatched local size",
            Zip64TestOptions {
                mismatch_local_size: true,
                ..Zip64TestOptions::default()
            },
        ),
        (
            "multi disk",
            Zip64TestOptions {
                multi_disk: true,
                ..Zip64TestOptions::default()
            },
        ),
        (
            "missing cd extra",
            Zip64TestOptions {
                omit_cd_extra: true,
                ..Zip64TestOptions::default()
            },
        ),
    ] {
        let bytes = build_zip64_docx_bytes(&entries, &options)?;
        let source = DocumentSource::from_bytes(bytes)?;
        assert!(
            matches!(
                parse_docx(&source),
                Err(DocsightError::MalformedDocument { .. })
            ),
            "expected malformed error for {label}"
        );
    }

    let bomb_payload = vec![b'A'; 128 * 1024];
    let bomb_entries: [(&str, &[u8]); 4] = [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("word/document.xml", document.as_bytes()),
        ("word/bomb.xml", &bomb_payload),
    ];
    let bomb_bytes = build_zip64_docx_bytes(&bomb_entries, &Zip64TestOptions::default())?;
    let bomb_source = DocumentSource::from_bytes(bomb_bytes)?;
    assert!(matches!(
        parse_docx(&bomb_source),
        Err(DocsightError::ResourceLimit { resource, .. })
            if resource == "package compression ratio"
    ));

    let mut flag_mismatch = build_zip64_docx_bytes(&entries, &Zip64TestOptions::default())?;
    flag_mismatch[6] |= 0x08;
    let flag_source = DocumentSource::from_bytes(flag_mismatch)?;
    assert!(matches!(
        parse_docx(&flag_source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn streams_multi_megabyte_docx_without_materializing_source()
-> Result<(), Box<dyn std::error::Error>> {
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let unique = format!(
        "docsight_stream_docx_{}_{}.docx",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    let path = std::env::temp_dir().join(unique);
    let _guard = TempFileGuard(path.clone());

    let content_types = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let filler = "LedgerEntry0123456789ABCDEF ".repeat(100_000);
    let mut xml = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>"#);
    xml.push_str(&filler);
    xml.push_str("</w:t></w:r></w:p></w:body></w:document>");
    assert!(xml.len() > 2 * 1024 * 1024);

    let file = std::fs::File::create(&path)?;
    let mut writer = ZipWriter::new(std::io::BufWriter::new(file));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(content_types)?;
    writer.start_file("_rels/.rels", options)?;
    writer.write_all(rels)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(xml.as_bytes())?;
    writer.finish()?.into_inner()?;

    let source = DocumentSource::open_streaming(&path)?;
    assert!(!source.is_materialized());
    assert!(source.size_bytes() > 2 * 1024 * 1024);

    let parsed = parse_docx(&source)?;
    assert!(!source.is_materialized());
    assert_eq!(parsed.blocks.len(), 1);
    assert_eq!(parsed.blocks[0].text().len(), filler.len());
    Ok(())
}
