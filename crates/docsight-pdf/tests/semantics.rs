use docsight_core::{DocsightError, DocumentSource, FormFieldKind, Origin, Rect};
use docsight_pdf::PdfDocument;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use sha2::{Digest, Sha256};
use std::io::Write;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn build_pdf(objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, (dict, stream)) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        match stream {
            Some(data) => {
                pdf.extend_from_slice(format!("{} 0 obj\n{dict}\nstream\n", index + 1).as_bytes());
                pdf.extend_from_slice(data);
                pdf.extend_from_slice(b"\nendstream\nendobj\n");
            }
            None => {
                pdf.extend_from_slice(format!("{} 0 obj\n{dict}\nendobj\n", index + 1).as_bytes());
            }
        }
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn zlib_compress(bytes: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    encoder.finish()
}

fn outlined_rotated_pdf(pages_extra: &str, page_extra: &str, content: &str) -> Vec<u8> {
    const FONT: &[u8] = include_bytes!("../../docsight-fonts/assets/LiberationSans-Regular.ttf");
    let widths = vec!["500"; 95].join(" ");
    build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        (
            format!("<< /Type /Pages /Kids [3 0 R] /Count 1{pages_extra} >>"),
            None,
        ),
        (
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100]{page_extra} /Resources << /Font << /F1 4 0 R >> >> /Contents 7 0 R >>"
            ),
            None,
        ),
        (
            format!(
                "<< /Type /Font /Subtype /TrueType /BaseFont /LiberationSans /FirstChar 32 /LastChar 126 /Widths [{widths}] /FontDescriptor 5 0 R /Encoding /WinAnsiEncoding >>"
            ),
            None,
        ),
        (
            "<< /Type /FontDescriptor /FontName /LiberationSans /Flags 32 /FontBBox [-543 -303 1305 981] /ItalicAngle 0 /Ascent 905 /Descent -212 /CapHeight 729 /StemV 80 /FontFile2 6 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} /Length1 {} >>", FONT.len(), FONT.len()),
            Some(FONT.to_vec()),
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.as_bytes().to_vec()),
        ),
    ])
}

fn has_dark_pixels(pixels: &[u8]) -> bool {
    pixels
        .chunks_exact(3)
        .any(|rgb| rgb[0] < 180 || rgb[1] < 180 || rgb[2] < 180)
}

#[test]
fn rotate_and_user_unit_transform_geometry_and_crop_pixels_identically() -> TestResult {
    let content = "0 0 0 rg BT /F1 12 Tf 20 60 Td (North) Tj ET";
    for (pages_extra, page_extra, exp_w, exp_h, exp_rot, exp_unit, exp_bbox) in [
        (
            " /Rotate 90",
            "",
            100.0_f32,
            200.0_f32,
            90_u16,
            1.0_f32,
            Rect::new(57.6, 20.0, 69.6, 50.0)?,
        ),
        (
            "",
            " /Rotate 180",
            200.0_f32,
            100.0_f32,
            180_u16,
            1.0_f32,
            Rect::new(150.0, 57.6, 180.0, 69.6)?,
        ),
        (
            "",
            " /Rotate -90",
            100.0_f32,
            200.0_f32,
            270_u16,
            1.0_f32,
            Rect::new(30.4, 150.0, 42.4, 180.0)?,
        ),
        (
            "",
            " /Rotate 90 /UserUnit 2",
            200.0_f32,
            400.0_f32,
            90_u16,
            2.0_f32,
            Rect::new(115.2, 40.0, 139.2, 100.0)?,
        ),
    ] {
        let bytes = outlined_rotated_pdf(pages_extra, page_extra, content);
        let source = DocumentSource::from_bytes(bytes)?;
        let pdf = PdfDocument::open(&source)?;
        let info = pdf.info()?;
        assert_eq!(info.pages[0].width_pt, exp_w);
        assert_eq!(info.pages[0].height_pt, exp_h);

        let document = pdf.to_document()?;
        let page = &document.pages[0];
        assert_eq!(page.width_pt, exp_w);
        assert_eq!(page.height_pt, exp_h);
        assert_eq!(page.rotation, exp_rot);
        assert_eq!(page.user_unit, exp_unit);

        let page_view = pdf.page(1)?;
        assert_eq!(page_view.spans.len(), 1);
        let bbox = page_view.spans[0].bbox;
        assert!((bbox.x0 - exp_bbox.x0).abs() < 0.05, "x0: {bbox:?}");
        assert!((bbox.y0 - exp_bbox.y0).abs() < 0.05, "y0: {bbox:?}");
        assert!((bbox.x1 - exp_bbox.x1).abs() < 0.05, "x1: {bbox:?}");
        assert!((bbox.y1 - exp_bbox.y1).abs() < 0.05, "y1: {bbox:?}");

        let crop = pdf.rasterize(1, 72, Some(bbox))?;
        assert!(
            has_dark_pixels(&crop.pixels),
            "rotation {exp_rot} crop empty"
        );

        let full = pdf.rasterize(1, 72, None)?;
        assert_eq!(full.width_px, exp_w as u32);
        assert_eq!(full.height_px, exp_h as u32);
        assert!(has_dark_pixels(&full.pixels));
    }
    Ok(())
}

#[test]
fn invalid_rotate_and_user_unit_fail_closed() -> TestResult {
    for bad in [
        " /Rotate 45",
        " /Rotate 90.0",
        " /UserUnit 0",
        " /UserUnit -1.5",
    ] {
        let bytes = outlined_rotated_pdf("", bad, "q Q");
        let source = DocumentSource::from_bytes(bytes)?;
        let err = PdfDocument::open(&source).err();
        assert!(matches!(err, Some(DocsightError::MalformedDocument { .. })));
    }
    Ok(())
}

#[test]
fn outlines_preserve_nested_hierarchy_named_destinations_and_reject_cycles() -> TestResult {
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /Names << /Dests 8 0 R >> >>"
                .to_owned(),
            None,
        ),
        (
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Title (Overview) /Parent 5 0 R /First 7 0 R /Last 7 0 R /Dest [3 0 R /Fit] >>"
                .to_owned(),
            None,
        ),
        (
            "<< /Title (Details) /Parent 6 0 R /A << /S /GoTo /D (sec_two) >> >>".to_owned(),
            None,
        ),
        ("<< /Names [(sec_two) [4 0 R /Fit]] >>".to_owned(), None),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(doc.outlines.len(), 1);
    assert_eq!(doc.outlines[0].title, "Overview");
    assert_eq!(doc.outlines[0].level, 0);
    assert_eq!(doc.outlines[0].page, Some(1));
    assert_eq!(doc.outlines[0].children.len(), 1);
    assert_eq!(doc.outlines[0].children[0].title, "Details");
    assert_eq!(doc.outlines[0].children[0].level, 1);
    assert_eq!(doc.outlines[0].children[0].page, Some(2));
    assert_eq!(
        doc.outlines[0].children[0].destination.as_deref(),
        Some("sec_two")
    );

    let cyclic = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Outlines /First 5 0 R /Last 5 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Title (Loop) /Parent 4 0 R /Next 5 0 R >>".to_owned(),
            None,
        ),
    ]);
    let source = DocumentSource::from_bytes(cyclic)?;
    let err = PdfDocument::open(&source)?.to_document();
    assert!(matches!(err, Err(DocsightError::MalformedDocument { .. })));
    Ok(())
}

#[test]
fn page_labels_format_roman_prefixed_and_decimal_ranges() -> TestResult {
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /PageLabels << /Nums [0 << /S /r >> 2 << /P (A-) /S /D /St 1 >> 4 << /S /D /St 10 >>] >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R] /Count 5 >>".to_owned(),
            None,
        ),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    let pairs: Vec<(u32, &str)> = doc
        .page_labels
        .iter()
        .map(|entry| (entry.page, entry.label.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![(1, "i"), (2, "ii"), (3, "A-1"), (4, "A-2"), (5, "10")]
    );
    Ok(())
}

#[test]
fn structure_tree_extracts_roles_alt_text_mcids_and_rejects_cycles() -> TestResult {
    let bytes = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 4 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        (
            "<< /Type /StructTreeRoot /RoleMap << /TitleNote /Caption >> /K [5 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /StructElem /S /Document /P 4 0 R /K [6 0 R 7 0 R 8 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /StructElem /S /H1 /P 5 0 R /Pg 3 0 R /K 0 /Lang (en-US) >>".to_owned(),
            None,
        ),
        (
            "<< /Type /StructElem /S /Figure /P 5 0 R /Pg 3 0 R /Alt (Bar chart) /ActualText (Summary) /K << /Type /MCR /MCID 2 >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /StructElem /S /TitleNote /P 5 0 R /K 3 >>".to_owned(),
            None,
        ),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(doc.structure_tree.len(), 1);
    let root = &doc.structure_tree[0];
    assert_eq!(root.role, "Document");
    assert_eq!(root.origin, Origin::Structural);
    assert_eq!(root.children.len(), 3);
    assert_eq!(root.children[0].role, "H1");
    assert_eq!(root.children[0].page, Some(1));
    assert_eq!(root.children[0].mcids, vec![0]);
    assert_eq!(root.children[0].lang.as_deref(), Some("en-US"));
    assert_eq!(root.children[1].role, "Figure");
    assert_eq!(root.children[1].alt_text.as_deref(), Some("Bar chart"));
    assert_eq!(root.children[1].actual_text.as_deref(), Some("Summary"));
    assert_eq!(root.children[1].mcids, vec![2]);
    assert_eq!(root.children[2].role, "Caption");
    assert_eq!(root.children[2].mcids, vec![3]);

    let cyclic = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 4 0 R >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
        ("<< /Type /StructTreeRoot /K 5 0 R >>".to_owned(), None),
        (
            "<< /Type /StructElem /S /Document /K [5 0 R] >>".to_owned(),
            None,
        ),
    ]);
    let source = DocumentSource::from_bytes(cyclic)?;
    let err = PdfDocument::open(&source)?.to_document();
    assert!(matches!(err, Err(DocsightError::MalformedDocument { .. })));
    Ok(())
}

#[test]
fn acroform_fields_preserve_hierarchy_types_flags_and_rotated_bbox() -> TestResult {
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 6 0 R 7 0 R] >> >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Rotate 90 /Annots [5 0 R 6 0 R 7 0 R] >>".to_owned(),
            None,
        ),
        ("<< /T (person) /Kids [5 0 R] >>".to_owned(), None),
        (
            "<< /Type /Annot /Subtype /Widget /Parent 4 0 R /FT /Tx /T (name) /V (Ada) /DV (Anon) /Ff 3 /P 3 0 R /Rect [10 20 80 40] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /FT /Btn /T (agree) /V /Yes /P 3 0 R /Rect [10 50 25 65] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /FT /Ch /T (plan) /V [(Basic) (Pro)] /P 3 0 R /Rect [10 70 90 90] >>".to_owned(),
            None,
        ),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    assert!(doc.pages[0].overlays.is_empty());
    assert_eq!(doc.form_fields.len(), 3);

    let text = &doc.form_fields[0];
    assert_eq!(text.name, "person.name");
    assert_eq!(text.field_type, FormFieldKind::Text);
    assert_eq!(text.value.as_deref(), Some("Ada"));
    assert_eq!(text.default_value.as_deref(), Some("Anon"));
    assert!(text.read_only);
    assert!(text.required);
    assert_eq!(text.page, Some(1));
    assert_eq!(text.bbox, Some(Rect::new(20.0, 10.0, 40.0, 80.0)?));

    let checkbox = &doc.form_fields[1];
    assert_eq!(checkbox.name, "agree");
    assert_eq!(checkbox.field_type, FormFieldKind::Checkbox);
    assert_eq!(checkbox.value.as_deref(), Some("Yes"));

    let choice = &doc.form_fields[2];
    assert_eq!(choice.name, "plan");
    assert_eq!(choice.field_type, FormFieldKind::Choice);
    assert_eq!(choice.value.as_deref(), Some("Basic, Pro"));
    Ok(())
}

#[test]
fn xmp_metadata_parses_fields_and_rejects_xxe() -> TestResult {
    let xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<!-- <!ENTITY ignored "ok"> -->
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about=""
      xmlns:d="http://purl.org/dc/elements/1.1/"
      xmlns:xap="http://ns.adobe.com/xap/1.0/"
      xmlns:p="http://ns.adobe.com/pdf/1.3/"
      xap:CreatorTool="DocTool"
      p:Producer="DocProducer">
      <d:title><rdf:Alt><rdf:li xml:lang="en">English</rdf:li><rdf:li xml:lang="x-default">Quarterly Summary</rdf:li></rdf:Alt></d:title>
      <d:creator><rdf:Seq><rdf:li>Alice</rdf:li><rdf:li>Bob</rdf:li></rdf:Seq></d:creator>
      <d:description><rdf:Alt><rdf:li xml:lang="x-default">Report overview <![CDATA[<!ENTITY safe "yes">]]></rdf:li></rdf:Alt></d:description>
      <d:subject><rdf:Bag><rdf:li>alpha</rdf:li><rdf:li>beta</rdf:li></rdf:Bag></d:subject>
      <xap:CreateDate>2026-01-02T03:04:05Z</xap:CreateDate>
      <xap:ModifyDate>2026-01-03T04:05:06Z</xap:ModifyDate>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /Metadata 4 0 R >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
        (
            format!("<< /Type /Metadata /Subtype /XML /Length {} >>", xmp.len()),
            Some(xmp.to_vec()),
        ),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    let meta = doc.xmp_metadata.ok_or("missing XMP metadata")?;
    assert_eq!(meta.title.as_deref(), Some("Quarterly Summary"));
    assert_eq!(meta.creators, vec!["Alice", "Bob"]);
    assert_eq!(
        meta.description.as_deref(),
        Some("Report overview <!ENTITY safe \"yes\">")
    );
    assert_eq!(meta.creator_tool.as_deref(), Some("DocTool"));
    assert_eq!(meta.producer.as_deref(), Some("DocProducer"));
    assert_eq!(meta.create_date.as_deref(), Some("2026-01-02T03:04:05Z"));
    assert_eq!(meta.modify_date.as_deref(), Some("2026-01-03T04:05:06Z"));
    assert_eq!(meta.subjects, vec!["alpha", "beta"]);

    for hostile in [
        br#"<!DOCTYPE x [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><x:xmpmeta xmlns:x="adobe:ns:meta/"/>"#.as_slice(),
        br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><!ENTITY bad "1"></x:xmpmeta>"#.as_slice(),
        br#"<x:xmpmeta xmlns:x="adobe:ns:meta/">&xxe;</x:xmpmeta>"#.as_slice(),
    ] {
        let hostile_pdf = build_pdf(&[
            ("<< /Type /Catalog /Pages 2 0 R /Metadata 4 0 R >>".to_owned(), None),
            ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
            ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
            (
                format!("<< /Type /Metadata /Subtype /XML /Length {} >>", hostile.len()),
                Some(hostile.to_vec()),
            ),
        ]);
        let source = DocumentSource::from_bytes(hostile_pdf)?;
        let err = PdfDocument::open(&source)?.to_document();
        assert!(matches!(err, Err(DocsightError::MalformedDocument { .. })));
    }
    Ok(())
}

#[test]
fn embedded_attachments_record_metadata_and_exact_sha256() -> TestResult {
    let payload = b"hello attachment bytes\n";
    let compressed = zlib_compress(payload)?;
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [(notes.txt) 4 0 R] >> >> >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(), None),
        (
            "<< /Type /Filespec /F (notes.txt) /UF (notes.txt) /Desc (Supplemental note) /EF << /F 5 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /EmbeddedFile /Subtype /text#2Fplain /Filter /FlateDecode /Length {} >>",
                compressed.len()
            ),
            Some(compressed),
        ),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(doc.attachments.len(), 1);
    let record = &doc.attachments[0];
    assert_eq!(record.name, "notes.txt");
    assert_eq!(record.description.as_deref(), Some("Supplemental note"));
    assert_eq!(record.mime_type.as_deref(), Some("text/plain"));
    assert_eq!(record.size_bytes, payload.len() as u64);
    assert_eq!(record.sha256, sha256_hex(payload));
    Ok(())
}

#[test]
fn rich_annotations_preserve_author_subject_modified_reply_and_quad_points() -> TestResult {
    let bytes = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Rotate 90 /Annots [4 0 R 5 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Highlight /Rect [10 20 60 35] /Contents (Check figure) /T (Reviewer) /Subj (Review) /M (D:20260101120000Z) /QuadPoints [10 35 60 35 10 20 60 20] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Text /Rect [10 20 30 40] /Contents (Confirmed) /T (Editor) /IRT 4 0 R >>".to_owned(),
            None,
        ),
    ]);
    let source = DocumentSource::from_bytes(bytes)?;
    let doc = PdfDocument::open(&source)?.to_document()?;
    let overlays = &doc.pages[0].overlays;
    assert_eq!(overlays.len(), 2);

    let first = &overlays[0];
    assert_eq!(first.subtype.as_deref(), Some("Highlight"));
    assert_eq!(first.author.as_deref(), Some("Reviewer"));
    assert_eq!(first.subject.as_deref(), Some("Review"));
    assert_eq!(first.modified.as_deref(), Some("D:20260101120000Z"));
    assert_eq!(first.in_reply_to, None);
    assert_eq!(
        first.quad_points,
        vec![[[35.0, 10.0], [35.0, 60.0], [20.0, 10.0], [20.0, 60.0]]]
    );

    let reply = &overlays[1];
    assert_eq!(reply.subtype.as_deref(), Some("Text"));
    assert_eq!(reply.author.as_deref(), Some("Editor"));
    assert_eq!(reply.in_reply_to.as_deref(), Some(first.id.as_str()));

    let bad_quad = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Highlight /Rect [10 20 60 35] /QuadPoints [10 20 30 40] >>"
                .to_owned(),
            None,
        ),
    ]);
    let err = PdfDocument::open(&DocumentSource::from_bytes(bad_quad)?)?.to_document();
    assert!(matches!(err, Err(DocsightError::MalformedDocument { .. })));
    Ok(())
}

#[test]
fn radio_groups_standalone_widgets_and_file_attachment_annotations_work() -> TestResult {
    let payload = b"attached via annotation";
    let bytes = build_pdf(&[
        (
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R 6 0 R 7 0 R 8 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /FT /Btn /Ff 32768 /T (tier) /V /Gold /Kids [5 0 R 6 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Parent 4 0 R /P 3 0 R /Rect [10 10 20 20] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Parent 4 0 R /P 3 0 R /Rect [30 10 40 20] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /FT /Sig /Ff 1 /T (approval) /P 3 0 R /Rect [10 40 90 60] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /FileAttachment /Rect [100 100 120 120] /FS 9 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Filespec /UF (ann.bin) /EF << /UF 10 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /EmbeddedFile /Subtype /application#2Foctet-stream /Length {} >>",
                payload.len()
            ),
            Some(payload.to_vec()),
        ),
    ]);
    let doc = PdfDocument::open(&DocumentSource::from_bytes(bytes)?)?.to_document()?;
    assert_eq!(doc.form_fields.len(), 2);
    assert_eq!(doc.form_fields[0].name, "tier");
    assert_eq!(doc.form_fields[0].field_type, FormFieldKind::Radio);
    assert_eq!(doc.form_fields[0].value.as_deref(), Some("Gold"));
    assert_eq!(doc.form_fields[0].page, Some(1));
    assert_eq!(
        doc.form_fields[0].bbox,
        Some(Rect::new(10.0, 180.0, 20.0, 190.0)?)
    );
    assert_eq!(doc.form_fields[1].name, "approval");
    assert_eq!(doc.form_fields[1].field_type, FormFieldKind::Signature);
    assert!(doc.form_fields[1].read_only);
    assert_eq!(doc.attachments.len(), 1);
    assert_eq!(doc.attachments[0].name, "ann.bin");
    assert_eq!(
        doc.attachments[0].mime_type.as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(doc.attachments[0].size_bytes, payload.len() as u64);
    assert_eq!(doc.attachments[0].sha256, sha256_hex(payload));
    Ok(())
}

#[test]
fn hybrid_scanned_and_invisible_text_layers_emit_typed_warnings() -> TestResult {
    let raw_rgb = vec![
        240_u8, 240, 240, 240, 240, 240, 240, 240, 240, 240, 240, 240,
    ];
    let image_and_watermark = "q 90 0 0 90 5 5 cm /Im0 Do Q BT /F1 8 Tf 10 10 Td (DRAFT) Tj ET";
    let hybrid_bytes = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Font << /F1 4 0 R >> /XObject << /Im0 5 0 R >> >> /Contents 6 0 R >>".to_owned(),
            None,
        ),
        ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(), None),
        (
            format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>",
                raw_rgb.len()
            ),
            Some(raw_rgb.clone()),
        ),
        (
            format!("<< /Length {} >>", image_and_watermark.len()),
            Some(image_and_watermark.as_bytes().to_vec()),
        ),
    ]);
    let hybrid_doc =
        PdfDocument::open(&DocumentSource::from_bytes(hybrid_bytes)?)?.to_document()?;
    assert!(
        hybrid_doc
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_HYBRID_SCANNED_PAGE")
    );
    assert!(
        !hybrid_doc
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_PAGE_HAS_NO_TEXT_LAYER")
    );
    assert!(
        !hybrid_doc
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_INVISIBLE_TEXT_LAYER")
    );

    let invisible_ocr =
        "q 90 0 0 90 5 5 cm /Im0 Do Q BT /F1 10 Tf 3 Tr 10 20 Td (Scanned Text) Tj ET";
    let ocr_bytes = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Font << /F1 4 0 R >> /XObject << /Im0 5 0 R >> >> /Contents 6 0 R >>".to_owned(),
            None,
        ),
        ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(), None),
        (
            format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>",
                raw_rgb.len()
            ),
            Some(raw_rgb),
        ),
        (
            format!("<< /Length {} >>", invisible_ocr.len()),
            Some(invisible_ocr.as_bytes().to_vec()),
        ),
    ]);
    let ocr_doc = PdfDocument::open(&DocumentSource::from_bytes(ocr_bytes)?)?.to_document()?;
    assert!(
        ocr_doc
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_INVISIBLE_TEXT_LAYER")
    );
    assert!(
        ocr_doc
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_HYBRID_SCANNED_PAGE")
    );
    Ok(())
}

fn empty_dag_objects(
    catalog: &str,
    leaf: &str,
    branch_prefix: &str,
) -> Vec<(String, Option<Vec<u8>>)> {
    let levels = 20_usize;
    let mut objects = vec![
        (catalog.to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
    ];
    for level in 0..levels {
        let next = 5 + level;
        objects.push((format!("{branch_prefix} [{next} 0 R {next} 0 R] >>"), None));
    }
    objects.push((leaf.to_owned(), None));
    objects
}

#[test]
fn empty_binary_dags_fail_closed_with_resource_limit() -> TestResult {
    let name_dag = empty_dag_objects(
        "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
        "<< /Names [] >>",
        "<< /Kids",
    );
    let err = PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&name_dag))?)?.to_document();
    assert!(matches!(
        err,
        Err(DocsightError::ResourceLimit { resource, limit: 50_000 }) if resource == "PDF name tree nodes"
    ));

    let num_dag = empty_dag_objects(
        "<< /Type /Catalog /Pages 2 0 R /PageLabels 4 0 R >>",
        "<< /Nums [] >>",
        "<< /Kids",
    );
    let err = PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&num_dag))?)?.to_document();
    assert!(matches!(
        err,
        Err(DocsightError::ResourceLimit { resource, limit: 50_000 }) if resource == "PDF number tree nodes"
    ));

    let form_dag = empty_dag_objects(
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>",
        "<< /Kids [] >>",
        "<< /Kids",
    );
    let err = PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&form_dag))?)?.to_document();
    assert!(matches!(
        err,
        Err(DocsightError::ResourceLimit { resource, limit: 50_000 }) if resource == "PDF form field nodes"
    ));

    let mut struct_dag = vec![
        (
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot << /K 4 0 R >> >>".to_owned(),
            None,
        ),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            None,
        ),
    ];
    for level in 0..20_usize {
        let next = 5 + level;
        struct_dag.push((format!("[{next} 0 R {next} 0 R]"), None));
    }
    struct_dag.push(("[]".to_owned(), None));
    let err =
        PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&struct_dag))?)?.to_document();
    assert!(matches!(
        err,
        Err(DocsightError::ResourceLimit { resource, limit: 50_000 }) if resource == "PDF structure tree nodes"
    ));
    Ok(())
}

#[test]
fn typeless_indirect_widget_is_preserved_as_overlay() -> TestResult {
    let bytes = build_pdf(&[
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Rect [10 10 40 30] /Contents (Placeholder) >>"
                .to_owned(),
            None,
        ),
    ]);
    let doc = PdfDocument::open(&DocumentSource::from_bytes(bytes)?)?.to_document()?;
    assert!(doc.form_fields.is_empty());
    assert_eq!(doc.pages[0].overlays.len(), 1);
    assert_eq!(doc.pages[0].overlays[0].subtype.as_deref(), Some("Widget"));
    assert_eq!(doc.pages[0].overlays[0].text, "Placeholder");
    Ok(())
}
