use docsight_core::{
    BlockContent, DocsightError, DocumentSource, FloatingWrap, HeaderFooterKind,
    HeaderFooterVariant, NoteKind, TabAlignment, TrackedChangeKind, VerticalAlignment,
};
use docsight_ooxml::parse_docx;
use std::io::{Cursor, Write};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const WP_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
const PIC_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";

const REL_MAIN: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const REL_HEADER: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/header";
const REL_FOOTER: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer";
const REL_STYLES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles";
const REL_NUMBERING: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering";
const REL_THEME: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme";
const REL_FOOTNOTES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes";
const REL_ENDNOTES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes";
const REL_COMMENTS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments";
const REL_CUSTOM_PROPS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties";
const REL_IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const REL_HYPERLINK: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink";

fn content_types(overrides: &[(&str, &str)]) -> String {
    let items: String = overrides
        .iter()
        .map(|(part, ct)| format!(r#"<Override PartName="{part}" ContentType="{ct}"/>"#))
        .collect();
    format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/>{items}</Types>"#
    )
}

fn rels_xml(entries: &[(&str, &str, &str, Option<&str>)]) -> String {
    let items: String = entries
        .iter()
        .map(|(id, kind, target, mode)| match mode {
            Some(m) => format!(
                r#"<Relationship Id="{id}" Type="{kind}" Target="{target}" TargetMode="{m}"/>"#
            ),
            None => format!(r#"<Relationship Id="{id}" Type="{kind}" Target="{target}"/>"#),
        })
        .collect();
    format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{items}</Relationships>"#
    )
}

fn build_zip(parts: &[(&str, Vec<u8>)]) -> Result<DocumentSource, Box<dyn std::error::Error>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    for (name, bytes) in parts {
        writer.start_file(*name, options)?;
        writer.write_all(bytes)?;
    }
    Ok(DocumentSource::from_bytes(writer.finish()?.into_inner())?)
}

fn tiny_png() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    Ok(docsight_core::encode_png(1, 1, &[12, 80, 190])?)
}

#[test]
fn strict_content_types_and_per_part_rels_resolve_nonstandard_parts() -> TestResult {
    let png = tiny_png()?;
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}"><w:body><w:p><w:r><w:t>Body</w:t><w:footnoteReference w:id="1"/><w:endnoteReference w:id="2"/></w:r></w:p><w:sectPr><w:headerReference w:type="default" r:id="rHdr"/><w:footerReference w:type="default" r:id="rFtr"/><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr></w:body></w:document>"#
    );
    let header = format!(
        r#"<w:hdr xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:a="{A_NS}"><w:p><w:hyperlink r:id="rHdrLink"><w:r><w:t>HeaderLink</w:t></w:r></w:hyperlink><w:r><w:drawing><a:blip r:embed="rHdrImg"/></w:drawing></w:r></w:p></w:hdr>"#
    );
    let footer = format!(
        r#"<w:ftr xmlns:w="{W_NS}" xmlns:r="{R_NS}"><w:p><w:r><w:t>FooterText</w:t></w:r></w:p></w:ftr>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:a="{A_NS}"><w:footnote w:id="1"><w:p><w:hyperlink r:id="rFnLink"><w:r><w:t>FnRef</w:t></w:r></w:hyperlink><w:r><w:drawing><a:blip r:embed="rFnImg"/></w:drawing></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}" xmlns:r="{R_NS}"><w:endnote w:id="2"><w:p><w:hyperlink r:id="rEnLink"><w:r><w:t>EnRef</w:t></w:r></w:hyperlink></w:p></w:endnote></w:endnotes>"#
    );
    let comments = format!(
        r#"<w:comments xmlns:w="{W_NS}" xmlns:r="{R_NS}"><w:comment w:id="3" w:author="Alex"><w:p><w:hyperlink r:id="rCmtLink"><w:r><w:t>CmtRef</w:t></w:r></w:hyperlink></w:p></w:comment></w:comments>"#
    );
    let rogue_header =
        format!(r#"<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>Rogue</w:t></w:r></w:p></w:hdr>"#);

    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/custom/banner.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml",
                ),
                (
                    "/word/custom/bottom.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml",
                ),
                (
                    "/word/footnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml",
                ),
                (
                    "/word/endnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml",
                ),
                (
                    "/word/comments.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rHdr", REL_HEADER, "custom/banner.xml", None),
                ("rFtr", REL_FOOTER, "custom/bottom.xml", None),
                ("rFn", REL_FOOTNOTES, "footnotes.xml", None),
                ("rEn", REL_ENDNOTES, "endnotes.xml", None),
                ("rCmt", REL_COMMENTS, "comments.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/custom/banner.xml", header.into_bytes()),
        (
            "word/custom/_rels/banner.xml.rels",
            rels_xml(&[
                ("rHdrImg", REL_IMAGE, "../assets/hdr.png", None),
                (
                    "rHdrLink",
                    REL_HYPERLINK,
                    "https://example.invalid/hdr",
                    Some("External"),
                ),
            ])
            .into_bytes(),
        ),
        ("word/custom/bottom.xml", footer.into_bytes()),
        ("word/header99.xml", rogue_header.into_bytes()),
        ("word/footnotes.xml", footnotes.into_bytes()),
        (
            "word/_rels/footnotes.xml.rels",
            rels_xml(&[
                ("rFnImg", REL_IMAGE, "assets/fn.png", None),
                (
                    "rFnLink",
                    REL_HYPERLINK,
                    "https://example.invalid/fn",
                    Some("External"),
                ),
            ])
            .into_bytes(),
        ),
        ("word/endnotes.xml", endnotes.into_bytes()),
        (
            "word/_rels/endnotes.xml.rels",
            rels_xml(&[(
                "rEnLink",
                REL_HYPERLINK,
                "https://example.invalid/en",
                Some("External"),
            )])
            .into_bytes(),
        ),
        ("word/comments.xml", comments.into_bytes()),
        (
            "word/_rels/comments.xml.rels",
            rels_xml(&[(
                "rCmtLink",
                REL_HYPERLINK,
                "https://example.invalid/cmt",
                Some("External"),
            )])
            .into_bytes(),
        ),
        ("word/assets/hdr.png", png.clone()),
        ("word/assets/fn.png", png),
    ])?;

    let doc = parse_docx(&source)?;
    let hdr = doc.sections[0]
        .header_footer(HeaderFooterKind::Header, HeaderFooterVariant::Default)
        .ok_or("header missing")?;
    assert_eq!(hdr.part, "/word/custom/banner.xml");
    assert_eq!(hdr.text, "HeaderLink");
    let ftr = doc.sections[0]
        .header_footer(HeaderFooterKind::Footer, HeaderFooterVariant::Default)
        .ok_or("footer missing")?;
    assert_eq!(ftr.part, "/word/custom/bottom.xml");
    assert_eq!(ftr.text, "FooterText");

    let link_targets: Vec<&str> = doc.links.iter().map(|l| l.target.as_str()).collect();
    assert!(link_targets.contains(&"https://example.invalid/hdr"));
    assert!(link_targets.contains(&"https://example.invalid/fn"));
    assert!(link_targets.contains(&"https://example.invalid/en"));
    assert!(link_targets.contains(&"https://example.invalid/cmt"));

    let res_targets: Vec<&str> = doc.resources.iter().map(|r| r.target.as_str()).collect();
    assert!(res_targets.contains(&"word/assets/hdr.png"));
    assert!(res_targets.contains(&"word/assets/fn.png"));
    assert!(
        !doc.sections[0]
            .headers_footers
            .iter()
            .any(|h| h.text.contains("Rogue"))
    );
    Ok(())
}

#[test]
fn theme_fonts_colors_and_custom_properties_resolve_deterministically() -> TestResult {
    let theme = format!(
        r#"<a:theme xmlns:a="{A_NS}" name="Sample"><a:themeElements><a:clrScheme name="Sample"><a:dk1><a:srgbClr val="111111"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1><a:dk2><a:srgbClr val="223344"/></a:dk2><a:lt2><a:srgbClr val="EEEEEE"/></a:lt2><a:accent1><a:srgbClr val="204080"/></a:accent1><a:accent2><a:srgbClr val="804020"/></a:accent2><a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink></a:clrScheme><a:fontScheme name="Sample"><a:majorFont><a:latin typeface="Display Latin"/><a:ea typeface="Display EA"/><a:cs typeface="Display CS"/></a:majorFont><a:minorFont><a:latin typeface="Body Latin"/><a:ea typeface="Body EA"/><a:cs typeface="Body CS"/></a:minorFont></a:fontScheme></a:themeElements></a:theme>"#
    );
    let custom = r#"<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/custom-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes"><property pid="2" name="Department"><vt:lpwstr>Engineering</vt:lpwstr></property><property pid="3" name="Revision"><vt:i4>7</vt:i4></property></Properties>"#;
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}"><w:style w:type="paragraph" w:styleId="TitleLike"><w:rPr><w:rFonts w:asciiTheme="majorHAnsi" w:eastAsiaTheme="majorEastAsia" w:csTheme="majorBidi"/><w:color w:themeColor="accent1"/></w:rPr></w:style></w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:pPr><w:pStyle w:val="TitleLike"/></w:pPr><w:r><w:t>Heading</w:t></w:r></w:p><w:p><w:r><w:rPr><w:rFonts w:asciiTheme="minorAscii" w:eastAsiaTheme="minorEastAsia" w:csTheme="minorBidi"/><w:color w:themeColor="accent2"/><w:szCs w:val="28"/><w:bCs/><w:iCs/><w:strike/><w:caps/><w:smallCaps/><w:vanish/><w:highlight w:val="yellow"/></w:rPr><w:t>Styled</w:t></w:r></w:p><w:sectPr/></w:body></w:document>"#
    );

    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
                (
                    "/word/theme/theme1.xml",
                    "application/vnd.openxmlformats-officedocument.theme+xml",
                ),
                (
                    "/docProps/custom.xml",
                    "application/vnd.openxmlformats-officedocument.custom-properties+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[
                ("rMain", REL_MAIN, "word/document.xml", None),
                ("rCustom", REL_CUSTOM_PROPS, "docProps/custom.xml", None),
            ])
            .into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rStyles", REL_STYLES, "styles.xml", None),
                ("rTheme", REL_THEME, "theme/theme1.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/styles.xml", styles.into_bytes()),
        ("word/theme/theme1.xml", theme.into_bytes()),
        ("docProps/custom.xml", custom.as_bytes().to_vec()),
    ])?;

    let doc = parse_docx(&source)?;
    assert_eq!(
        doc.metadata
            .custom_properties
            .get("Department")
            .map(String::as_str),
        Some("Engineering")
    );
    assert_eq!(
        doc.metadata
            .custom_properties
            .get("Revision")
            .map(String::as_str),
        Some("7")
    );

    let first_run = &doc.blocks[0].inline_runs[0].format;
    assert_eq!(first_run.font_family.as_deref(), Some("Display Latin"));
    assert_eq!(first_run.font_family_ea.as_deref(), Some("Display EA"));
    assert_eq!(first_run.font_family_cs.as_deref(), Some("Display CS"));
    assert_eq!(first_run.color_argb, Some(0xFF20_4080));

    let second_run = &doc.blocks[1].inline_runs[0].format;
    assert_eq!(second_run.font_family.as_deref(), Some("Body Latin"));
    assert_eq!(second_run.font_family_ea.as_deref(), Some("Body EA"));
    assert_eq!(second_run.font_family_cs.as_deref(), Some("Body CS"));
    assert_eq!(second_run.color_argb, Some(0xFF80_4020));
    assert_eq!(second_run.font_size_cs_pt, Some(14.0));
    assert_eq!(second_run.bold_cs, Some(true));
    assert_eq!(second_run.italic_cs, Some(true));
    assert_eq!(second_run.strike, Some(true));
    assert_eq!(second_run.caps, Some(true));
    assert_eq!(second_run.small_caps, Some(true));
    assert_eq!(second_run.vanish, Some(true));
    assert_eq!(second_run.highlight.as_deref(), Some("yellow"));
    Ok(())
}

#[test]
fn bookmarks_sdt_tracked_changes_and_complex_fields_extract_cleanly() -> TestResult {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:sdt><w:sdtPr><w:alias w:val="Summary"/></w:sdtPr><w:sdtContent>
            <w:p>
              <w:bookmarkStart w:id="10" w:name="intro_mark"/>
              <w:r><w:t>Start </w:t></w:r>
              <w:sdt><w:sdtPr><w:tag w:val="inline"/></w:sdtPr><w:sdtContent><w:r><w:t>Control </w:t></w:r></w:sdtContent></w:sdt>
              <w:ins w:id="1" w:author="Sam" w:date="2026-01-01T00:00:00Z"><w:r><w:t>Added</w:t></w:r></w:ins>
              <w:del w:id="2" w:author="Pat" w:date="2026-01-02T00:00:00Z"><w:r><w:delText>Removed</w:delText></w:r></w:del>
              <w:moveFrom w:id="3" w:author="Kim"><w:r><w:delText>OldSpot</w:delText></w:r></w:moveFrom>
              <w:moveTo w:id="4" w:author="Kim"><w:r><w:t> NewSpot</w:t></w:r></w:moveTo>
              <w:bookmarkEnd w:id="10"/>
            </w:p>
          </w:sdtContent></w:sdt>
          <w:p>
            <w:r><w:t>Date </w:t></w:r>
            <w:r><w:fldChar w:fldCharType="begin"/></w:r>
            <w:r><w:instrText> DATE </w:instrText></w:r>
            <w:r><w:fldChar w:fldCharType="separate"/></w:r>
            <w:r><w:t>2026-05-01</w:t></w:r>
            <w:r><w:fldChar w:fldCharType="end"/></w:r>
            <w:r><w:t> Page </w:t></w:r>
            <w:r><w:fldChar w:fldCharType="begin"/></w:r>
            <w:r><w:instrText> PAGE </w:instrText></w:r>
            <w:r><w:fldChar w:fldCharType="separate"/></w:r>
            <w:r><w:t>7</w:t></w:r>
            <w:r><w:fldChar w:fldCharType="end"/></w:r>
          </w:p>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[(
                "/word/document.xml",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            )])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
    ])?;

    let doc = parse_docx(&source)?;
    assert_eq!(doc.blocks.len(), 2);
    assert_eq!(doc.blocks[0].text(), "Start Control Added NewSpot");
    let run_text_0: String = doc.blocks[0]
        .inline_runs
        .iter()
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(run_text_0, doc.blocks[0].text());

    assert_eq!(doc.bookmarks.len(), 1);
    assert_eq!(doc.bookmarks[0].id, "10");
    assert_eq!(doc.bookmarks[0].name, "intro_mark");
    assert_eq!(doc.bookmarks[0].block_id, Some(doc.blocks[0].id));

    assert_eq!(doc.tracked_changes.insertions, 2);
    assert_eq!(doc.tracked_changes.deletions, 2);
    assert_eq!(doc.tracked_changes.records.len(), 4);
    assert!(
        doc.tracked_changes
            .records
            .iter()
            .any(|r| r.kind == TrackedChangeKind::Insert
                && r.author.as_deref() == Some("Sam")
                && r.text == "Added"
                && r.block_id == Some(doc.blocks[0].id))
    );
    assert!(
        doc.tracked_changes
            .records
            .iter()
            .any(|r| r.kind == TrackedChangeKind::Delete
                && r.author.as_deref() == Some("Pat")
                && r.text == "Removed")
    );
    assert!(
        doc.tracked_changes
            .records
            .iter()
            .any(|r| r.kind == TrackedChangeKind::MoveFrom && r.text == "OldSpot")
    );
    assert!(
        doc.tracked_changes
            .records
            .iter()
            .any(|r| r.kind == TrackedChangeKind::MoveTo && r.text == " NewSpot")
    );

    assert_eq!(doc.blocks[1].text(), "Date 2026-05-01 Page [PAGE]");
    let run_text_1: String = doc.blocks[1]
        .inline_runs
        .iter()
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(run_text_1, doc.blocks[1].text());
    Ok(())
}

#[test]
fn numbering_overrides_table_styles_borders_tabs_columns_and_anchor_parse() -> TestResult {
    let png = tiny_png()?;
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W_NS}">
          <w:abstractNum w:abstractNumId="1">
            <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
            <w:lvl w:ilvl="1"><w:start w:val="1"/><w:lvlRestart w:val="0"/><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%2)"/></w:lvl>
          </w:abstractNum>
          <w:num w:numId="5">
            <w:abstractNumId w:val="1"/>
            <w:lvlOverride w:ilvl="0"><w:lvl w:ilvl="0"><w:start w:val="10"/><w:numFmt w:val="upperRoman"/><w:lvlText w:val="%1:"/></w:lvl></w:lvlOverride>
          </w:num>
        </w:numbering>"#
    );
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="table" w:styleId="GridAccent">
            <w:tblStylePr w:type="firstRow"><w:tcPr><w:shd w:fill="112233"/></w:tcPr></w:tblStylePr>
            <w:tblStylePr w:type="band1Horz"><w:tcPr><w:shd w:fill="AABBCC"/></w:tcPr></w:tblStylePr>
            <w:tblStylePr w:type="band2Horz"><w:tcPr><w:shd w:fill="DDEEFF"/></w:tcPr></w:tblStylePr>
            <w:tblStylePr w:type="lastRow"><w:tcPr><w:shd w:fill="445566"/></w:tcPr></w:tblStylePr>
          </w:style>
        </w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:wp="{WP_NS}" xmlns:a="{A_NS}" xmlns:pic="{PIC_NS}"><w:body>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>Top One</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>Sub A</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>Top Two</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>Sub B</w:t></w:r></w:p>
          <w:p><w:pPr><w:pBdr><w:top w:val="single" w:sz="8" w:color="334455"/></w:pBdr><w:tabs><w:tab w:val="right" w:pos="7200" w:leader="dot"/></w:tabs></w:pPr><w:r><w:t>Bordered</w:t></w:r></w:p>
          <w:tbl>
            <w:tblPr><w:tblStyle w:val="GridAccent"/><w:tblLook w:firstRow="1" w:lastRow="1" w:firstColumn="0" w:lastColumn="0" w:noHBand="0" w:noVBand="1"/></w:tblPr>
            <w:tr><w:trPr><w:tblHeader/><w:cantSplit/><w:trHeight w:val="600" w:hRule="exact"/></w:trPr><w:tc><w:tcPr><w:vAlign w:val="center"/></w:tcPr><w:p><w:r><w:t>H</w:t></w:r></w:p></w:tc></w:tr>
            <w:tr><w:tc><w:tcPr><w:vAlign w:val="bottom"/></w:tcPr><w:p><w:r><w:t>R1</w:t></w:r></w:p></w:tc></w:tr>
            <w:tr><w:tc><w:p><w:r><w:t>R2</w:t></w:r></w:p></w:tc></w:tr>
            <w:tr><w:tc><w:p><w:r><w:t>End</w:t></w:r></w:p></w:tc></w:tr>
          </w:tbl>
          <w:p><w:r><w:drawing><wp:anchor><wp:positionH relativeFrom="page"><wp:posOffset>127000</wp:posOffset></wp:positionH><wp:positionV relativeFrom="margin"><wp:posOffset>254000</wp:posOffset></wp:positionV><wp:extent cx="635000" cy="381000"/><wp:wrapSquare wrapText="bothSides"/><wp:docPr id="1" descr="FloatLogo"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r></w:p>
          <w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:cols w:equalWidth="0"><w:col w:w="3000" w:space="400"/><w:col w:w="6000" w:space="0"/></w:cols></w:sectPr>
        </w:body></w:document>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
                (
                    "/word/numbering.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rStyles", REL_STYLES, "styles.xml", None),
                ("rNum", REL_NUMBERING, "numbering.xml", None),
                ("rImg", REL_IMAGE, "media/dot.png", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/styles.xml", styles.into_bytes()),
        ("word/numbering.xml", numbering.into_bytes()),
        ("word/media/dot.png", png),
    ])?;

    let doc = parse_docx(&source)?;
    let markers: Vec<Option<&str>> = doc
        .blocks
        .iter()
        .filter_map(|b| match &b.content {
            BlockContent::ListItem(item) => Some(item.marker.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        markers,
        vec![Some("X:"), Some("a)"), Some("XI:"), Some("b)")]
    );

    let bordered = &doc.blocks[4].format;
    assert_eq!(
        bordered
            .borders
            .and_then(|b| b[0])
            .map(|b| (b.width_pt, b.color_argb)),
        Some((1.0, 0xFF33_4455))
    );
    assert_eq!(bordered.tab_stops.len(), 1);
    assert_eq!(bordered.tab_stops[0].position_pt, 360.0);
    assert_eq!(bordered.tab_stops[0].alignment, TabAlignment::Right);
    assert_eq!(bordered.tab_stops[0].leader.as_deref(), Some("dot"));

    let (_, table) = doc.tables().next().ok_or("table missing")?;
    assert_eq!(table.header_rows, 1);
    assert_eq!(table.cant_split_rows, vec![0]);
    assert_eq!(
        table.row_heights_pt[0].map(|h| (h.height_pt, h.exact)),
        Some((30.0, true))
    );
    assert_eq!(table.cells[0].format.fill_argb, Some(0xFF11_2233));
    assert_eq!(
        table.cells[0].format.vertical_alignment,
        Some(VerticalAlignment::Center)
    );
    assert_eq!(table.cells[1].format.fill_argb, Some(0xFFAA_BBCC));
    assert_eq!(
        table.cells[1].format.vertical_alignment,
        Some(VerticalAlignment::Bottom)
    );
    assert_eq!(table.cells[2].format.fill_argb, Some(0xFFDD_EEFF));
    assert_eq!(table.cells[3].format.fill_argb, Some(0xFF44_5566));

    let sec = &doc.sections[0];
    assert_eq!(sec.columns, 2);
    assert_eq!(sec.column_widths_pt, Some(vec![150.0, 300.0]));
    assert_eq!(sec.column_spacings_pt, Some(vec![20.0, 0.0]));

    let (_, figure) = doc.figures().next().ok_or("figure missing")?;
    let anchor = figure.floating.as_ref().ok_or("floating anchor missing")?;
    assert_eq!(anchor.offset_x_pt, 10.0);
    assert_eq!(anchor.offset_y_pt, 20.0);
    assert_eq!(anchor.wrap, FloatingWrap::Square);
    assert_eq!(anchor.horizontal_from.as_deref(), Some("page"));
    assert_eq!(anchor.vertical_from.as_deref(), Some("margin"));
    assert_eq!(figure.width_pt, Some(50.0));
    assert_eq!(figure.height_pt, Some(30.0));
    Ok(())
}

#[test]
fn footnote_anchor_paths_match_body_paragraphs_and_preserve_note_kind() -> TestResult {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:r><w:t>First</w:t><w:footnoteReference w:id="1"/></w:r></w:p>
          <w:p><w:r><w:t>Second</w:t><w:endnoteReference w:id="2"/></w:r></w:p>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}"><w:footnote w:id="1"><w:p><w:r><w:t>Foot text</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}"><w:endnote w:id="2"><w:p><w:r><w:t>End text</w:t></w:r></w:p></w:endnote></w:endnotes>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/footnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml",
                ),
                (
                    "/word/endnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rFn", REL_FOOTNOTES, "footnotes.xml", None),
                ("rEn", REL_ENDNOTES, "endnotes.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/footnotes.xml", footnotes.into_bytes()),
        ("word/endnotes.xml", endnotes.into_bytes()),
    ])?;

    let doc = parse_docx(&source)?;
    let notes: Vec<_> = doc
        .notes()
        .map(|(_, n)| (n.kind, n.anchor_path.as_deref()))
        .collect();
    assert_eq!(
        notes,
        vec![
            (NoteKind::Footnote, Some("/word/document.xml::body/p[1]")),
            (NoteKind::Endnote, Some("/word/document.xml::body/p[2]")),
        ]
    );
    Ok(())
}

#[test]
fn strict_opc_rejects_missing_main_part_invalid_rels_and_content_types() -> TestResult {
    let bare_doc = format!(r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/></w:body></w:document>"#);
    let missing_main = build_zip(&[
        ("[Content_Types].xml", content_types(&[]).into_bytes()),
        ("word/document.xml", bare_doc.clone().into_bytes()),
    ])?;
    assert!(matches!(
        parse_docx(&missing_main),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let bad_rel = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[(
                "/word/document.xml",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            )])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[
                ("rMain", REL_MAIN, "word/document.xml", None),
                ("rBad", REL_STYLES, "../escape.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", bare_doc.clone().into_bytes()),
    ])?;
    assert!(matches!(
        parse_docx(&bad_rel),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let bad_ct = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/../escape.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        ("word/document.xml", bare_doc.into_bytes()),
    ])?;
    assert!(matches!(
        parse_docx(&bad_ct),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn font_table_custom_xml_table_sdt_precedence_and_complex_field_guards() -> TestResult {
    let font_table = format!(
        r#"<w:fonts xmlns:w="{W_NS}"><w:font w:name="Source Serif"><w:panose1 w:val="02040503050406030204"/><w:charset w:val="00"/><w:family w:val="roman"/><w:pitch w:val="variable"/><w:altName w:val="Liberation Serif"/></w:font></w:fonts>"#
    );
    let custom_item = r#"<meta><department>Research</department></meta>"#;
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="table" w:styleId="GridAccent">
            <w:tblStylePr w:type="firstRow"><w:tcPr><w:shd w:fill="FF0000"/></w:tcPr></w:tblStylePr>
          </w:style>
        </w:styles>"#
    );
    let png = tiny_png()?;
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:wp="{WP_NS}" xmlns:a="{A_NS}" xmlns:pic="{PIC_NS}">
          <w:body>
            <w:customXml w:element="note"><w:customXmlPr/><w:p><w:r><w:t>Wrapped</w:t></w:r></w:p></w:customXml>
            <w:ins w:id="99" w:author="Editor" w:date="2026-01-01T00:00:00Z">
              <w:p><w:del w:id="100" w:author="Editor"><w:r><w:delText>A</w:delText><w:tab/><w:delText>B</w:delText><w:noBreakHyphen/><w:delText>C</w:delText><w:br/><w:delText>D</w:delText></w:r></w:del></w:p>
            </w:ins>
            <w:p><w:hyperlink r:id="rLink"><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> PAGE </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>1</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r></w:hyperlink></w:p>
            <w:p><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> TITLE </w:instrText></w:r><w:r><w:t>Kept</w:t></w:r></w:p>
            <w:tbl>
              <w:tblPr><w:tblStyle w:val="GridAccent"/><w:tblLook w:firstRow="1"/><w:shd w:fill="00FF00"/></w:tblPr>
              <w:sdt><w:sdtPr/><w:sdtContent>
                <w:tr><w:trPr><w:tblHeader/></w:trPr><w:tc><w:p><w:r><w:t>H1</w:t><w:drawing><wp:anchor><wp:positionH relativeFrom="page"><wp:posOffset>127000</wp:posOffset></wp:positionH><wp:positionV relativeFrom="margin"><wp:posOffset>254000</wp:posOffset></wp:positionV><wp:extent cx="635000" cy="381000"/><wp:wrapSquare/><wp:docPr id="2" name="CellFloat"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r></w:p></w:tc></w:tr>
              </w:sdtContent></w:sdt>
              <w:tr><w:tc><w:p><w:r><w:t>Body</w:t></w:r></w:p></w:tc></w:tr>
              <w:tr><w:trPr><w:tblHeader/></w:trPr><w:sdt><w:sdtPr/><w:sdtContent><w:tc><w:p><w:r><w:t>LateHdr</w:t></w:r></w:p></w:tc></w:sdtContent></w:sdt></w:tr>
            </w:tbl>
            <w:sectPr/>
          </w:body>
        </w:document>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
                (
                    "/word/fontTable.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.fontTable+xml",
                ),
                ("/customXml/item1.xml", "application/xml"),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rStyles", REL_STYLES, "styles.xml", None),
                (
                    "rFonts",
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/fontTable",
                    "fontTable.xml",
                    None,
                ),
                (
                    "rCustom",
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml",
                    "../customXml/item1.xml",
                    None,
                ),
                ("rImg", REL_IMAGE, "media/cell.png", None),
                (
                    "rLink",
                    REL_HYPERLINK,
                    "https://example.invalid/page",
                    Some("External"),
                ),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/styles.xml", styles.into_bytes()),
        ("word/fontTable.xml", font_table.into_bytes()),
        ("customXml/item1.xml", custom_item.as_bytes().to_vec()),
        ("word/media/cell.png", png),
    ])?;

    let doc = parse_docx(&source)?;
    assert_eq!(doc.font_table.len(), 1);
    assert_eq!(doc.font_table[0].name, "Source Serif");
    assert_eq!(
        doc.font_table[0].alt_name.as_deref(),
        Some("Liberation Serif")
    );
    assert_eq!(
        doc.font_table[0].panose1.as_deref(),
        Some("02040503050406030204")
    );
    assert_eq!(doc.custom_xml_parts.len(), 1);
    assert_eq!(doc.custom_xml_parts[0].path, "customXml/item1.xml");
    assert_eq!(doc.custom_xml_parts[0].sha256.len(), 64);
    assert!(doc.blocks.iter().any(|b| b.text() == "Wrapped"));
    assert!(doc.blocks.iter().any(|b| b.text() == "Kept"));
    assert!(
        doc.warnings
            .iter()
            .any(|w| w.code == "DOCX_COMPLEX_FIELD_UNCLOSED")
    );
    assert!(doc.links.iter().any(|l| !l.text.is_empty()));
    let outer_rev = doc
        .tracked_changes
        .records
        .iter()
        .find(|r| r.id == "99")
        .ok_or("missing outer tracked change record")?;
    assert_eq!(outer_rev.author.as_deref(), Some("Editor"));
    let del_rev = doc
        .tracked_changes
        .records
        .iter()
        .find(|r| r.id == "100")
        .ok_or("missing deleted tracked change record")?;
    assert_eq!(del_rev.text, "A\tB\u{2011}C\nD");

    let (_, table) = doc.tables().next().ok_or("missing table")?;
    assert_eq!(table.header_rows, 1);
    assert_eq!(table.rows, 3);
    assert_eq!(table.cells[0].format.fill_argb, Some(0xFFFF_0000));
    assert!(
        table.cells[0]
            .blocks
            .iter()
            .any(|b| matches!(b.content, BlockContent::Figure(ref f) if f.floating.is_some()))
    );

    let bad_fld_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:fldChar w:fldCharType="bogus"/></w:r></w:p><w:sectPr/></w:body></w:document>"#
    );
    let bad_fld_src = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[(
                "/word/document.xml",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            )])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        ("word/document.xml", bad_fld_doc.into_bytes()),
    ])?;
    assert!(matches!(
        parse_docx(&bad_fld_src),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let too_many_cols: String = (0..65)
        .map(|_| r#"<w:col w:w="100"/>"#)
        .collect::<Vec<_>>()
        .join("");
    let bad_cols_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body><w:p/><w:sectPr><w:cols w:equalWidth="0">{too_many_cols}</w:cols></w:sectPr></w:body></w:document>"#
    );
    let bad_cols_src = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[(
                "/word/document.xml",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            )])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        ("word/document.xml", bad_cols_doc.into_bytes()),
    ])?;
    let many_cols = parse_docx(&bad_cols_src)?;
    assert_eq!(many_cols.sections.len(), 1);
    assert_eq!(many_cols.sections[0].columns, 65);
    Ok(())
}

#[test]
fn table_cell_note_and_comment_anchors_record_cell_paths() -> TestResult {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:tbl><w:tr><w:tc><w:p>
            <w:commentRangeStart w:id="3"/>
            <w:r><w:t>Cell</w:t><w:footnoteReference w:id="1"/><w:endnoteReference w:id="2"/></w:r>
            <w:commentRangeEnd w:id="3"/>
          </w:p></w:tc></w:tr></w:tbl>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}"><w:footnote w:id="1"><w:p><w:r><w:t>Cell fn</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}"><w:endnote w:id="2"><w:p><w:r><w:t>Cell en</w:t></w:r></w:p></w:endnote></w:endnotes>"#
    );
    let comments = format!(
        r#"<w:comments xmlns:w="{W_NS}"><w:comment w:id="3" w:author="Reviewer"><w:p><w:r><w:t>Cell cmt</w:t></w:r></w:p></w:comment></w:comments>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/footnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml",
                ),
                (
                    "/word/endnotes.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml",
                ),
                (
                    "/word/comments.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rFn", REL_FOOTNOTES, "footnotes.xml", None),
                ("rEn", REL_ENDNOTES, "endnotes.xml", None),
                ("rCmt", REL_COMMENTS, "comments.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/document.xml", document.into_bytes()),
        ("word/footnotes.xml", footnotes.into_bytes()),
        ("word/endnotes.xml", endnotes.into_bytes()),
        ("word/comments.xml", comments.into_bytes()),
    ])?;

    let doc = parse_docx(&source)?;
    let expected = Some("/word/document.xml::body/tbl[1]/tr[1]/tc[1]/p[1]");
    for (_, note) in doc.notes() {
        assert_eq!(note.anchor_path.as_deref(), expected);
    }
    assert_eq!(doc.comments.len(), 1);
    assert_eq!(doc.comments[0].anchor_path.as_deref(), expected);
    Ok(())
}

#[test]
fn table_style_row_policies_and_val_zero_overrides() -> TestResult {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="table" w:styleId="PolicyGrid">
            <w:tblPr>
              <w:tblBorders>
                <w:top w:val="single" w:sz="8" w:color="222222"/>
                <w:bottom w:val="single" w:sz="8" w:color="222222"/>
              </w:tblBorders>
            </w:tblPr>
            <w:trPr>
              <w:cantSplit/>
              <w:trHeight w:val="400" w:hRule="exact"/>
            </w:trPr>
            <w:tcPr>
              <w:vAlign w:val="center"/>
            </w:tcPr>
            <w:tblStylePr w:type="firstRow">
              <w:trPr><w:tblHeader/></w:trPr>
              <w:tcPr><w:vAlign w:val="bottom"/></w:tcPr>
            </w:tblStylePr>
          </w:style>
        </w:styles>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:tbl>
            <w:tblPr>
              <w:tblStyle w:val="PolicyGrid"/>
              <w:tblLook w:firstRow="1"/>
            </w:tblPr>
            <w:tr>
              <w:tc><w:p><w:r><w:t>H</w:t></w:r></w:p></w:tc>
            </w:tr>
            <w:tr>
              <w:trPr><w:cantSplit w:val="0"/></w:trPr>
              <w:tc><w:tcPr><w:vAlign w:val="top"/></w:tcPr><w:p><w:r><w:t>B1</w:t></w:r></w:p></w:tc>
            </w:tr>
            <w:tr>
              <w:tc><w:p><w:r><w:t>B2</w:t></w:r></w:p></w:tc>
            </w:tr>
          </w:tbl>
          <w:tbl>
            <w:tblPr>
              <w:tblStyle w:val="PolicyGrid"/>
              <w:tblLook w:firstRow="1"/>
            </w:tblPr>
            <w:tr>
              <w:trPr><w:tblHeader w:val="0"/></w:trPr>
              <w:tc><w:p><w:r><w:t>NoHeader</w:t></w:r></w:p></w:tc>
            </w:tr>
          </w:tbl>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[("rStyles", REL_STYLES, "styles.xml", None)]).into_bytes(),
        ),
        ("word/styles.xml", styles.into_bytes()),
        ("word/document.xml", document.into_bytes()),
    ])?;

    let doc = parse_docx(&source)?;
    let tables: Vec<_> = doc.tables().map(|(_, t)| t).collect();
    assert_eq!(tables.len(), 2);

    let first = tables[0];
    assert_eq!(first.header_rows, 1);
    assert_eq!(first.cant_split_rows, vec![0, 2]);
    assert_eq!(first.row_heights_pt.len(), 3);
    for height in &first.row_heights_pt {
        let spec = height.ok_or("missing inherited row height")?;
        assert!((spec.height_pt - 20.0).abs() < 0.01);
        assert!(spec.exact);
    }
    assert_eq!(
        first.cells[0].format.vertical_alignment,
        Some(VerticalAlignment::Bottom)
    );
    assert!(first.cells[0].format.borders[0].is_some());
    assert_eq!(
        first.cells[1].format.vertical_alignment,
        Some(VerticalAlignment::Top)
    );
    assert_eq!(
        first.cells[2].format.vertical_alignment,
        Some(VerticalAlignment::Center)
    );
    assert!(first.cells[2].format.borders[2].is_some());

    let second = tables[1];
    assert_eq!(second.header_rows, 0);
    Ok(())
}

#[test]
fn multilevel_numbering_pstyle_is_lgl_suppression_and_standard_formats() -> TestResult {
    let styles = format!(
        r#"<w:styles xmlns:w="{W_NS}">
          <w:style w:type="paragraph" w:styleId="ClauseL1"/>
          <w:style w:type="paragraph" w:styleId="ClauseL1Child">
            <w:basedOn w:val="ClauseL1"/>
          </w:style>
          <w:style w:type="paragraph" w:styleId="ClauseL1Plain">
            <w:basedOn w:val="ClauseL1"/>
            <w:pPr><w:numPr><w:numId w:val="0"/></w:numPr></w:pPr>
          </w:style>
          <w:style w:type="paragraph" w:styleId="ClauseL2"/>
        </w:styles>"#
    );
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W_NS}">
          <w:abstractNum w:abstractNumId="1">
            <w:lvl w:ilvl="0">
              <w:start w:val="1"/>
              <w:numFmt w:val="upperRoman"/>
              <w:pStyle w:val="ClauseL1"/>
              <w:lvlText w:val="%1."/>
            </w:lvl>
            <w:lvl w:ilvl="1">
              <w:start w:val="1"/>
              <w:numFmt w:val="lowerLetter"/>
              <w:isLgl/>
              <w:pStyle w:val="ClauseL2"/>
              <w:lvlText w:val="%1.%2"/>
            </w:lvl>
          </w:abstractNum>
          <w:abstractNum w:abstractNumId="2">
            <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="ordinal"/><w:lvlText w:val="%1"/></w:lvl>
            <w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="cardinalText"/><w:lvlText w:val="%2"/></w:lvl>
            <w:lvl w:ilvl="2"><w:start w:val="1"/><w:numFmt w:val="ordinalText"/><w:lvlText w:val="%3"/></w:lvl>
            <w:lvl w:ilvl="3"><w:start w:val="10"/><w:numFmt w:val="hex"/><w:lvlText w:val="0x%4"/></w:lvl>
            <w:lvl w:ilvl="4"><w:start w:val="1"/><w:numFmt w:val="chicago"/><w:lvlText w:val="%5"/></w:lvl>
            <w:lvl w:ilvl="5"><w:start w:val="1"/><w:numFmt w:val="decimalEnclosedCircle"/><w:lvlText w:val="%6"/></w:lvl>
            <w:lvl w:ilvl="6"><w:start w:val="1"/><w:numFmt w:val="decimalEnclosedParen"/><w:lvlText w:val="%7"/></w:lvl>
            <w:lvl w:ilvl="7"><w:start w:val="1"/><w:numFmt w:val="decimalEnclosedFullstop"/><w:lvlText w:val="%8"/></w:lvl>
          </w:abstractNum>
          <w:num w:numId="1"><w:abstractNumId w:val="1"/></w:num>
          <w:num w:numId="2"><w:abstractNumId w:val="2"/></w:num>
        </w:numbering>"#
    );
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:pPr><w:pStyle w:val="ClauseL1"/></w:pPr><w:r><w:t>Alpha</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ClauseL2"/></w:pPr><w:r><w:t>Beta</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ClauseL2"/></w:pPr><w:r><w:t>Gamma</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ClauseL1Child"/></w:pPr><w:r><w:t>Delta</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ClauseL1"/><w:numPr><w:numId w:val="0"/></w:numPr></w:pPr><w:r><w:t>DirectSuppressed</w:t></w:r></w:p>
          <w:p><w:pPr><w:pStyle w:val="ClauseL1Plain"/></w:pPr><w:r><w:t>StyleSuppressed</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F0</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F1</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="2"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F2</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="3"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F3</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="4"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F4</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="5"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F5</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="6"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F6</w:t></w:r></w:p>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="7"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>F7</w:t></w:r></w:p>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let source = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
                (
                    "/word/numbering.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[
                ("rStyles", REL_STYLES, "styles.xml", None),
                ("rNum", REL_NUMBERING, "numbering.xml", None),
            ])
            .into_bytes(),
        ),
        ("word/styles.xml", styles.into_bytes()),
        ("word/numbering.xml", numbering.into_bytes()),
        ("word/document.xml", document.into_bytes()),
    ])?;

    let doc = parse_docx(&source)?;
    assert!(
        !doc.warnings
            .iter()
            .any(|w| w.code == "DOCX_NUMBERING_UNRESOLVED"),
        "unexpected unresolved numbering warning: {:?}",
        doc.warnings
    );

    let markers: Vec<Option<String>> = doc
        .blocks
        .iter()
        .map(|block| match &block.content {
            BlockContent::ListItem(item) => item.marker.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        markers,
        vec![
            Some("I.".to_owned()),
            Some("1.1".to_owned()),
            Some("1.2".to_owned()),
            Some("II.".to_owned()),
            None,
            None,
            Some("1st".to_owned()),
            Some("one".to_owned()),
            Some("first".to_owned()),
            Some("0xA".to_owned()),
            Some("*".to_owned()),
            Some("\u{2460}".to_owned()),
            Some("\u{2474}".to_owned()),
            Some("\u{2488}".to_owned()),
        ]
    );
    assert!(matches!(
        doc.blocks[4].content,
        BlockContent::Paragraph(ref p) if p.text == "DirectSuppressed"
    ));
    assert!(matches!(
        doc.blocks[5].content,
        BlockContent::Paragraph(ref p) if p.text == "StyleSuppressed"
    ));

    let unsupported_num = format!(
        r#"<w:numbering xmlns:w="{W_NS}">
          <w:abstractNum w:abstractNumId="1">
            <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="japaneseCounting"/><w:lvlText w:val="%1."/></w:lvl>
          </w:abstractNum>
          <w:num w:numId="1"><w:abstractNumId w:val="1"/></w:num>
        </w:numbering>"#
    );
    let unsupported_doc = format!(
        r#"<w:document xmlns:w="{W_NS}"><w:body>
          <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>Fail</w:t></w:r></w:p>
          <w:sectPr/>
        </w:body></w:document>"#
    );
    let unsupported_src = build_zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                ),
                (
                    "/word/numbering.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml",
                ),
            ])
            .into_bytes(),
        ),
        (
            "_rels/.rels",
            rels_xml(&[("rMain", REL_MAIN, "word/document.xml", None)]).into_bytes(),
        ),
        (
            "word/_rels/document.xml.rels",
            rels_xml(&[("rNum", REL_NUMBERING, "numbering.xml", None)]).into_bytes(),
        ),
        ("word/numbering.xml", unsupported_num.into_bytes()),
        ("word/document.xml", unsupported_doc.into_bytes()),
    ])?;
    assert!(matches!(
        parse_docx(&unsupported_src),
        Err(DocsightError::UnsupportedFeature { .. })
    ));
    Ok(())
}
