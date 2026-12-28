use docsight_core::{
    Block, BlockContent, BlockKind, Bookmark, CellFormat, Document, DocumentFormat,
    DocumentMetadata, FigureBlock, FloatingAnchor, FloatingWrap, IrVersion, LayoutFlags, NoteBlock,
    NoteKind, ObjectId, ParagraphBlock, ParagraphFormat, Resource, ResourceKind, RowHeight,
    Section, SectionStart, SourceSpan, TableBlock, TableCell, TextAlignment, TrackedChanges,
    VerticalAlignment, canonical_violations,
};
use docsight_layout::{layout_docx, wrap_text};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn section(
    height_pt: f32,
    columns: u32,
    col_widths: Option<Vec<f32>>,
    col_spaces: Option<Vec<f32>>,
) -> Section {
    Section {
        id: ObjectId::new("sect", DIGEST, "/word/document.xml::body/sectPr[1]")
            .unwrap_or(ObjectId::EMPTY),
        section_index: 1,
        page_width_pt: Some(612.0),
        page_height_pt: Some(height_pt),
        margin_top_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        margin_bottom_pt: Some(72.0),
        margin_left_pt: Some(72.0),
        header_text: None,
        footer_text: None,
        start: SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: false,
        header_distance_pt: Some(36.0),
        footer_distance_pt: Some(36.0),
        columns,
        column_spacing_pt: Some(20.0),
        column_widths_pt: col_widths,
        column_spacings_pt: col_spaces,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: Vec::new(),
        last_block_id: None,
    }
}

fn para(
    index: u32,
    text: &str,
    format: ParagraphFormat,
    page_break_before: bool,
) -> Result<Block, docsight_core::DocsightError> {
    let path = format!("/word/document.xml::body/p[{index}]");
    Ok(Block {
        id: ObjectId::new("p", DIGEST, &path)?,
        kind: BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: index,
        source: SourceSpan::new(path),
        confidence: 1.0,
        flags: LayoutFlags {
            page_break_before,
            ..Default::default()
        },
        format,
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: text.to_owned(),
            style_id: None,
        }),
    })
}

fn make_doc(
    blocks: Vec<Block>,
    section: Section,
    resources: Vec<Resource>,
    bookmarks: Vec<Bookmark>,
) -> Document {
    Document {
        version: IrVersion::current(),
        id: "doc_layout_checks".to_owned(),
        sha256: DIGEST.to_owned(),
        format: DocumentFormat::Docx,
        size_bytes: 10,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![section],
        pages: Vec::new(),
        blocks,
        resources,
        links: Vec::new(),
        comments: Vec::new(),
        tracked_changes: TrackedChanges::default(),
        warnings: Vec::new(),
        outlines: Vec::new(),
        page_labels: Vec::new(),
        structure_tree: Vec::new(),
        form_fields: Vec::new(),
        xmp_metadata: None,
        attachments: Vec::new(),
        bookmarks,
        font_table: Vec::new(),
        custom_xml_parts: Vec::new(),
    }
}

fn cell(
    row: u32,
    col: u32,
    text: &str,
    v_align: Option<VerticalAlignment>,
) -> Result<TableCell, docsight_core::DocsightError> {
    let src = format!("/word/document.xml::body/tbl[1]/tr[{row}]/tc[{col}]");
    let p_src = format!("{src}/p[1]");
    let child = Block {
        id: ObjectId::new("p", DIGEST, &p_src)?,
        kind: BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new(p_src),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat {
            line_height_pt: Some(12.0),
            exact_line_height: true,
            space_after_pt: Some(0.0),
            ..Default::default()
        },
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: text.to_owned(),
            style_id: None,
        }),
    };
    Ok(TableCell {
        id: ObjectId::new("cell", DIGEST, &src)?,
        row,
        column: col,
        row_span: 1,
        column_span: 1,
        bbox: None,
        page: None,
        continuations: Vec::new(),
        format: CellFormat {
            vertical_alignment: v_align,
            ..Default::default()
        },
        text: text.to_owned(),
        blocks: vec![child],
        source: SourceSpan::new(src),
    })
}

#[test]
fn repeating_table_header_row_appears_on_continuation_page_without_overflow() -> TestResult {
    let mut cells = vec![cell(0, 0, "HeaderTitle", None)?];
    for row in 1..=6_u32 {
        cells.push(cell(row, 0, &format!("Row {row}"), None)?);
    }
    let table_block = Block {
        id: ObjectId::new("tbl", DIGEST, "/word/document.xml::body/tbl[1]")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 7,
            columns: 1,
            header_rows: 1,
            cells,
            column_widths_pt: Some(vec![200.0]),
            row_heights_pt: vec![
                Some(RowHeight {
                    height_pt: 24.0,
                    exact: true,
                });
                7
            ],
            cant_split_rows: vec![1, 2, 3, 4, 5, 6],
            detector: None,
        }),
    };
    let laid = layout_docx(make_doc(
        vec![table_block],
        section(250.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(canonical_violations(&laid.document).is_empty());
    assert!(laid.pages.len() >= 2);
    for page in &laid.pages {
        assert!(
            page.runs.iter().any(|run| run.text == "HeaderTitle"),
            "page {} missing repeated header",
            page.number
        );
        let max_y = page
            .runs
            .iter()
            .map(|run| run.bbox.y1)
            .fold(0.0_f32, f32::max);
        assert!(
            max_y <= page.height_pt - 72.0 + 0.5,
            "page {} overflowed bottom margin: {max_y}",
            page.number
        );
    }
    Ok(())
}

#[test]
fn table_row_height_and_vertical_alignment_position_cell_text() -> TestResult {
    let cells = vec![
        cell(0, 0, "Top", Some(VerticalAlignment::Top))?,
        cell(0, 1, "Mid", Some(VerticalAlignment::Center))?,
        cell(0, 2, "Bot", Some(VerticalAlignment::Bottom))?,
    ];
    let table_block = Block {
        id: ObjectId::new("tbl", DIGEST, "/word/document.xml::body/tbl[1]")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 3,
            header_rows: 0,
            cells,
            column_widths_pt: Some(vec![100.0, 100.0, 100.0]),
            row_heights_pt: vec![Some(RowHeight {
                height_pt: 60.0,
                exact: true,
            })],
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let laid = layout_docx(make_doc(
        vec![table_block],
        section(400.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let y_for = |label: &str| {
        laid.pages[0]
            .runs
            .iter()
            .find(|r| r.text == label)
            .map(|r| r.bbox.y0)
    };
    let top_y = y_for("Top").ok_or("Top missing")?;
    let mid_y = y_for("Mid").ok_or("Mid missing")?;
    let bot_y = y_for("Bot").ok_or("Bot missing")?;
    assert!(top_y < mid_y && mid_y < bot_y);
    assert!((mid_y - top_y - 24.0).abs() < 0.5);
    assert!((bot_y - top_y - 48.0).abs() < 0.5);
    Ok(())
}

#[test]
fn unequal_columns_offset_second_column_by_first_column_width_and_gap() -> TestResult {
    let p1 = para(
        1,
        "ColOne",
        ParagraphFormat {
            line_height_pt: Some(40.0),
            exact_line_height: true,
            ..Default::default()
        },
        false,
    )?;
    let p2 = para(
        2,
        "ColTwo",
        ParagraphFormat {
            line_height_pt: Some(40.0),
            exact_line_height: true,
            ..Default::default()
        },
        false,
    )?;
    let laid = layout_docx(make_doc(
        vec![p1, p2],
        section(200.0, 2, Some(vec![120.0, 240.0]), Some(vec![30.0, 0.0])),
        Vec::new(),
        Vec::new(),
    ))?;
    let b1 = laid.document.blocks[0].bbox.ok_or("b1 bbox")?;
    let b2 = laid.document.blocks[1].bbox.ok_or("b2 bbox")?;
    assert!((b1.x0 - 72.0).abs() < 0.1);
    assert!((b1.x1 - 192.0).abs() < 0.1);
    assert!((b2.x0 - 222.0).abs() < 0.1);
    assert!((b2.x1 - 462.0).abs() < 0.1);
    Ok(())
}

#[test]
fn floating_anchor_places_image_without_pushing_body_and_emits_warning() -> TestResult {
    let fig = Block {
        id: ObjectId::new("fig", DIGEST, "/word/document.xml::figure[1]")?,
        kind: BlockKind::Figure,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::figure[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(FigureBlock {
            alt_text: Some("Floating".to_owned()),
            caption: None,
            resource_id: Some("rImg".to_owned()),
            width_pt: Some(50.0),
            height_pt: Some(40.0),
            floating: Some(FloatingAnchor {
                offset_x_pt: 20.0,
                offset_y_pt: 15.0,
                wrap: FloatingWrap::Square,
                horizontal_from: Some("page".to_owned()),
                vertical_from: Some("page".to_owned()),
            }),
        }),
    };
    let body = para(2, "After floating", ParagraphFormat::default(), false)?;
    let resource = Resource {
        id: ObjectId::new("res", DIGEST, "word/media/f.png")?,
        kind: ResourceKind::Image,
        name: "rImg".to_owned(),
        target: "word/media/f.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        content_sha256: None,
    };
    let laid = layout_docx(make_doc(
        vec![fig, body],
        section(400.0, 1, None, None),
        vec![resource],
        Vec::new(),
    ))?;
    let fig_bbox = laid.document.blocks[0].bbox.ok_or("fig bbox")?;
    let body_bbox = laid.document.blocks[1].bbox.ok_or("body bbox")?;
    assert_eq!(
        (fig_bbox.x0, fig_bbox.y0, fig_bbox.x1, fig_bbox.y1),
        (20.0, 15.0, 70.0, 55.0)
    );
    assert!((body_bbox.y0 - 72.0).abs() < 0.01);
    assert!(
        laid.document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FLOATING_WRAP_APPROXIMATED")
    );
    Ok(())
}

#[test]
fn anchored_footnotes_sit_at_bottom_of_their_anchor_page() -> TestResult {
    let p1 = para(1, "Alpha", ParagraphFormat::default(), false)?;
    let p2 = para(2, "Beta", ParagraphFormat::default(), true)?;
    let bm = Bookmark {
        id: "1".to_owned(),
        name: "beta_mark".to_owned(),
        block_id: Some(p2.id),
        page: None,
    };
    let fn1 = Block {
        id: ObjectId::new("fn", DIGEST, "/word/footnotes.xml::footnote[1]")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 3,
        source: SourceSpan::new("/word/footnotes.xml::footnote[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "1".to_owned(),
            text: "Page one note".to_owned(),
            anchor_path: Some("/word/document.xml::body/p[1]".to_owned()),
        }),
    };
    let fn2 = Block {
        id: ObjectId::new("fn", DIGEST, "/word/footnotes.xml::footnote[2]")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 4,
        source: SourceSpan::new("/word/footnotes.xml::footnote[2]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "2".to_owned(),
            text: "Page two note".to_owned(),
            anchor_path: Some("/word/document.xml::body/p[2]".to_owned()),
        }),
    };
    let en = Block {
        id: ObjectId::new("en", DIGEST, "/word/endnotes.xml::endnote[1]")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 5,
        source: SourceSpan::new("/word/endnotes.xml::endnote[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Endnote,
            note_id: "1".to_owned(),
            text: "Trailing endnote".to_owned(),
            anchor_path: Some("/word/document.xml::body/p[1]".to_owned()),
        }),
    };
    let laid = layout_docx(make_doc(
        vec![p1, p2, fn1, fn2, en],
        section(400.0, 1, None, None),
        Vec::new(),
        vec![bm],
    ))?;
    assert!(canonical_violations(&laid.document).is_empty());
    let find_note = |id: &str| {
        laid.document
            .blocks
            .iter()
            .find(|b| matches!(&b.content, BlockContent::Note(n) if n.text == id))
    };
    let n1 = find_note("Page one note").ok_or("fn1 missing")?;
    let n2 = find_note("Page two note").ok_or("fn2 missing")?;
    let end = find_note("Trailing endnote").ok_or("en missing")?;
    assert_eq!(n1.page, Some(1));
    assert_eq!(n2.page, Some(2));
    assert_eq!(end.page, Some(2));
    assert!(n1.bbox.ok_or("n1 bbox")?.y0 > 280.0);
    assert!(n2.bbox.ok_or("n2 bbox")?.y0 > 280.0);
    assert!(end.bbox.ok_or("end bbox")?.y0 < 150.0);
    assert!(!laid.pages[0].fills.is_empty());
    assert!(!laid.pages[1].fills.is_empty());
    assert_eq!(laid.document.bookmarks[0].page, Some(2));
    Ok(())
}

#[test]
fn uax14_wrapping_handles_hyphens_zwsp_nbsp_and_non_breaking_hyphen() -> TestResult {
    let hyphen_lines = wrap_text("alpha-beta-gamma", 11.0, 62.0)?;
    assert!(hyphen_lines.len() >= 2);
    assert!(hyphen_lines[0].ends_with('-'));

    let nbsp_lines = wrap_text("alpha\u{00A0}beta", 11.0, 45.0)?;
    assert!(!nbsp_lines[0].ends_with('\u{00A0}'));

    let nbh_lines = wrap_text("alpha\u{2011}beta", 11.0, 45.0)?;
    assert!(!nbh_lines[0].ends_with('\u{2011}'));

    let zwsp_lines = wrap_text("alpha\u{200B}beta", 11.0, 45.0)?;
    assert!(zwsp_lines.len() >= 2);
    assert!(zwsp_lines[0].ends_with('\u{200B}'));
    Ok(())
}

#[test]
fn justification_distributes_slack_on_non_final_wrapped_lines() -> TestResult {
    let long = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twenty-one twenty-two";
    let p = para(
        1,
        long,
        ParagraphFormat {
            alignment: Some(TextAlignment::Justify),
            ..Default::default()
        },
        false,
    )?;
    let laid = layout_docx(make_doc(
        vec![p],
        section(400.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let line0_y = laid.pages[0].runs[0].bbox.y0;
    let line0: Vec<_> = laid.pages[0]
        .runs
        .iter()
        .filter(|r| (r.bbox.y0 - line0_y).abs() < 0.01)
        .collect();
    assert!(line0.len() >= 3);
    let last_x1 = line0.last().ok_or("empty line0")?.bbox.x1;
    assert!(
        (last_x1 - 540.0).abs() < 1.0,
        "justified line should span to right margin 540.0, got {last_x1}"
    );
    let last_y = laid.pages[0]
        .runs
        .iter()
        .map(|r| r.bbox.y0)
        .fold(0.0_f32, f32::max);
    let final_line: Vec<_> = laid.pages[0]
        .runs
        .iter()
        .filter(|r| (r.bbox.y0 - last_y).abs() < 0.01)
        .collect();
    assert_eq!(final_line.len(), 1);
    Ok(())
}

#[test]
fn rtl_mixed_line_reorders_visual_runs_and_sets_rtl_flag() -> TestResult {
    let p = para(1, "Hello שלום World", ParagraphFormat::default(), false)?;
    let laid = layout_docx(make_doc(
        vec![p],
        section(400.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let runs = &laid.pages[0].runs;
    assert!(runs.len() >= 2);
    let rtl_run = runs.iter().find(|r| r.rtl).ok_or("missing RTL run")?;
    assert!(rtl_run.text.contains('ש'));
    assert!(runs.windows(2).all(|w| w[0].bbox.x0 <= w[1].bbox.x0));
    Ok(())
}

#[test]
fn tall_anchor_reserves_footnote_space_and_overflow_clamps_with_warning() -> TestResult {
    let long_lines = (0..18)
        .map(|i| format!("Line number {i} fills vertical height steadily"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut tall = para(1, &long_lines, ParagraphFormat::default(), false)?;
    tall.source.path = "/word/document.xml::body/p[1]".to_owned();
    let fn1 = Block {
        id: ObjectId::new("note", DIGEST, "fn/tall")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/footnotes.xml::footnote[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "1".to_owned(),
            text: "Footnote reserved text".to_owned(),
            anchor_path: Some(tall.source.path.clone()),
        }),
    };
    let laid = layout_docx(make_doc(
        vec![tall, fn1],
        section(280.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(laid.pages.len() >= 2);
    let fn_block = laid.document.notes().next().ok_or("missing footnote")?.0;
    assert_eq!(fn_block.page, Some(1));
    let fn_top = fn_block.bbox.ok_or("missing fn bbox")?.y0;
    for run in &laid.pages[0].runs {
        if !run.text.starts_with("[Footnote") && !run.text.contains("reserved") {
            assert!(
                run.bbox.y1 <= fn_top + 0.01,
                "body run '{}' overlaps footnote at y0={fn_top}",
                run.text
            );
        }
    }

    let anchor_ov = para(10, "Anchor", ParagraphFormat::default(), false)?;
    let huge_fn = Block {
        id: ObjectId::new("note", DIGEST, "fn/huge")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/footnotes.xml::footnote[2]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "2".to_owned(),
            text: (0..40)
                .map(|i| format!("Huge footnote line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            anchor_path: Some(anchor_ov.source.path.clone()),
        }),
    };
    let ov_laid = layout_docx(make_doc(
        vec![anchor_ov, huge_fn],
        section(260.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(
        ov_laid
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FOOTNOTE_OVERFLOW")
    );
    let ov_fn = ov_laid.document.notes().next().ok_or("missing ov fn")?.0;
    assert!(ov_fn.bbox.ok_or("missing ov bbox")?.y0 >= 72.0);

    let cell_p = para(1, "Cell anchor", ParagraphFormat::default(), false)?;
    let cell_p_path = cell_p.source.path.clone();
    let tbl = Block {
        id: ObjectId::new("tbl", DIGEST, "tbl/fn")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 1,
            header_rows: 0,
            cells: vec![TableCell {
                id: ObjectId::new("cell", DIGEST, "cell/fn")?,
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: CellFormat::default(),
                text: "Cell anchor".to_owned(),
                blocks: vec![cell_p],
                source: SourceSpan::new("/word/document.xml::body/tbl[1]/tr[1]/tc[1]"),
            }],
            column_widths_pt: Some(vec![200.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let page2 = para(2, "Later", ParagraphFormat::default(), true)?;
    let cell_fn = Block {
        id: ObjectId::new("note", DIGEST, "fn/cell")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 3,
        source: SourceSpan::new("/word/footnotes.xml::footnote[3]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "3".to_owned(),
            text: "Table cell note".to_owned(),
            anchor_path: Some(cell_p_path),
        }),
    };
    let cell_laid = layout_docx(make_doc(
        vec![tbl, page2, cell_fn],
        section(400.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let cfn = cell_laid
        .document
        .notes()
        .next()
        .ok_or("missing cell fn")?
        .0;
    assert_eq!(cfn.page, Some(1));
    Ok(())
}

#[test]
fn justified_rtl_and_rich_mixed_bidi_preserve_direction_and_spacing() -> TestResult {
    let text = "שלום עולם בדיקה ארוכה מאוד שמתפרסת על פני שתי שורות לפחות כדי לבדוק יישור מלא לימין ולשמאל בעברית";
    let p = para(
        1,
        text,
        ParagraphFormat {
            alignment: Some(TextAlignment::Justify),
            ..Default::default()
        },
        false,
    )?;
    let laid = layout_docx(make_doc(
        vec![p],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(laid.pages[0].runs.iter().any(|r| r.rtl));

    let mut rich = para(2, "Hello שלום World", ParagraphFormat::default(), false)?;
    rich.inline_runs = vec![
        docsight_core::InlineRun {
            text: "Hello ".to_owned(),
            format: docsight_core::RunFormat::default(),
            source: SourceSpan::new("r1"),
        },
        docsight_core::InlineRun {
            text: "שלום".to_owned(),
            format: docsight_core::RunFormat::default(),
            source: SourceSpan::new("r2"),
        },
        docsight_core::InlineRun {
            text: " World".to_owned(),
            format: docsight_core::RunFormat::default(),
            source: SourceSpan::new("r3"),
        },
    ];
    let rich_laid = layout_docx(make_doc(
        vec![rich],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(rich_laid.pages[0].runs.iter().any(|r| r.rtl));
    assert!(
        rich_laid.pages[0]
            .runs
            .windows(2)
            .all(|w| w[0].bbox.x0 <= w[1].bbox.x0)
    );
    Ok(())
}

#[test]
fn exact_row_height_clips_floating_page_anchor_and_run_styles_apply() -> TestResult {
    let clipped_table = Block {
        id: ObjectId::new("tbl", DIGEST, "tbl/clip")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[clip]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 1,
            header_rows: 0,
            cells: vec![cell(0, 0, "One\nTwo\nThree\nFour", None)?],
            column_widths_pt: Some(vec![200.0]),
            row_heights_pt: vec![Some(RowHeight {
                height_pt: 12.0,
                exact: true,
            })],
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let clipped_laid = layout_docx(make_doc(
        vec![clipped_table],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(
        clipped_laid
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_ROW_CONTENT_CLIPPED")
    );
    for run in &clipped_laid.pages[0].runs {
        assert!(run.bbox.y1 <= 72.0 + 12.01);
    }

    let col1 = para(
        1,
        "ColOne",
        ParagraphFormat {
            line_height_pt: Some(40.0),
            exact_line_height: true,
            ..Default::default()
        },
        false,
    )?;
    let res = Resource {
        id: ObjectId::new("res", DIGEST, "word/media/float_page.png")?,
        kind: ResourceKind::Image,
        name: "rFloatPage".to_owned(),
        target: "word/media/float_page.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        content_sha256: None,
    };
    let fig = Block {
        id: ObjectId::new("fig", DIGEST, "fig/col2")?,
        kind: BlockKind::Figure,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/document.xml::figure[col2]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(FigureBlock {
            alt_text: None,
            caption: None,
            resource_id: Some("rFloatPage".to_owned()),
            width_pt: Some(20.0),
            height_pt: Some(20.0),
            floating: Some(FloatingAnchor {
                offset_x_pt: 15.0,
                offset_y_pt: 25.0,
                wrap: FloatingWrap::Square,
                horizontal_from: Some("page".to_owned()),
                vertical_from: Some("page".to_owned()),
            }),
        }),
    };
    let fig_laid = layout_docx(make_doc(
        vec![col1, fig],
        section(200.0, 2, Some(vec![100.0, 200.0]), Some(vec![24.0, 0.0])),
        vec![res],
        Vec::new(),
    ))?;
    assert!((fig_laid.pages[0].images[0].rect.x0 - 15.0).abs() < 0.01);

    let mut styled = para(
        3,
        "hiddenab\tZ",
        ParagraphFormat {
            borders: Some([
                Some(docsight_core::CellBorder {
                    width_pt: 1.0,
                    color_argb: 0xFF00_0000,
                }),
                None,
                None,
                None,
            ]),
            tab_stops: vec![docsight_core::TabStop {
                position_pt: 120.0,
                alignment: docsight_core::TabAlignment::Left,
                leader: None,
            }],
            ..Default::default()
        },
        false,
    )?;
    styled.inline_runs = vec![
        docsight_core::InlineRun {
            text: "hidden".to_owned(),
            format: docsight_core::RunFormat {
                vanish: Some(true),
                ..Default::default()
            },
            source: SourceSpan::new("r1"),
        },
        docsight_core::InlineRun {
            text: "ab\tZ".to_owned(),
            format: docsight_core::RunFormat {
                caps: Some(true),
                strike: Some(true),
                highlight: Some("yellow".to_owned()),
                ..Default::default()
            },
            source: SourceSpan::new("r2"),
        },
    ];
    let styled_laid = layout_docx(make_doc(
        vec![styled],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(
        !styled_laid.pages[0]
            .runs
            .iter()
            .any(|r| r.text.contains("hidden"))
    );
    let ab = styled_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text == "AB")
        .ok_or("missing uppercased AB run")?;
    assert!(ab.strike.is_some());
    assert_eq!(ab.highlight_argb, Some(0xFFFF_FF00));
    let z = styled_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text == "Z")
        .ok_or("missing tabbed Z run")?;
    assert!((z.bbox.x0 - (72.0 + 120.0)).abs() < 0.1);
    assert!(!styled_laid.pages[0].borders.is_empty());
    Ok(())
}

#[test]
fn cjk_rtl_indic_alt_font_layout_is_deterministic() -> TestResult {
    let fonts = docsight_fonts::FontBook::normalized()?;
    let mut cjk = para(1, "日本語", ParagraphFormat::default(), false)?;
    cjk.inline_runs = vec![docsight_core::InlineRun {
        text: "日本語".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Liberation Sans".to_owned()),
            font_family_ea: Some("Liberation Serif".to_owned()),
            ..Default::default()
        },
        source: SourceSpan::new("r1"),
    }];
    let cjk_err = docsight_layout::layout_docx_with_fonts(
        make_doc(
            vec![cjk],
            section(300.0, 1, None, None),
            Vec::new(),
            Vec::new(),
        ),
        &fonts,
    )
    .err()
    .ok_or("expected fail-closed missing CJK glyph error")?;
    assert!(
        cjk_err.to_string().contains("Liberation Serif"),
        "expected EA-routed font name in error: {cjk_err}"
    );

    let mut indic = para(2, "नमस्ते", ParagraphFormat::default(), false)?;
    indic.inline_runs = vec![docsight_core::InlineRun {
        text: "नमस्ते".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Liberation Sans".to_owned()),
            font_family_cs: Some("Liberation Mono".to_owned()),
            ..Default::default()
        },
        source: SourceSpan::new("r2"),
    }];
    let indic_err = docsight_layout::layout_docx_with_fonts(
        make_doc(
            vec![indic],
            section(300.0, 1, None, None),
            Vec::new(),
            Vec::new(),
        ),
        &fonts,
    )
    .err()
    .ok_or("expected fail-closed missing Indic glyph error")?;
    assert!(
        indic_err.to_string().contains("Liberation Mono"),
        "expected CS-routed font name in error: {indic_err}"
    );

    let mut p = para(3, "Hello שלום", ParagraphFormat::default(), false)?;
    p.inline_runs = vec![docsight_core::InlineRun {
        text: "Hello שלום".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Missing Primary".to_owned()),
            font_family_cs: Some("Liberation Sans".to_owned()),
            ..Default::default()
        },
        source: SourceSpan::new("r3"),
    }];
    let mut doc = make_doc(
        vec![p],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    );
    doc.font_table.push(docsight_core::FontDeclaration {
        name: "Missing Primary".to_owned(),
        alt_name: Some("Liberation Sans".to_owned()),
        ..Default::default()
    });
    let first = docsight_layout::layout_docx_with_fonts(doc.clone(), &fonts)?;
    let second = docsight_layout::layout_docx_with_fonts(doc, &fonts)?;
    assert_eq!(first.pages, second.pages);
    assert_eq!(first.fonts.fingerprint(), second.fonts.fingerprint());
    assert!(
        first
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FONT_ALT_NAME_USED")
    );
    Ok(())
}

#[test]
fn spilled_footnote_anchor_and_oversized_table_footnote_do_not_collide_or_fail() -> TestResult {
    let lead = para(
        1,
        "Lead1\nLead2\nLead3\nLead4\nLead5",
        ParagraphFormat::default(),
        false,
    )?;
    let mut spilled = para(
        2,
        "KeepA\nKeepB\nKeepC\nKeepD",
        ParagraphFormat::default(),
        false,
    )?;
    spilled.flags.keep_lines = true;
    spilled.source.path = "/word/document.xml::body/p[2]".to_owned();
    let fn_spilled = Block {
        id: ObjectId::new("note", DIGEST, "fn/spilled")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 3,
        source: SourceSpan::new("/word/footnotes.xml::footnote[spilled]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "1".to_owned(),
            text: "Spilled fn".to_owned(),
            anchor_path: Some(spilled.source.path.clone()),
        }),
    };
    let spilled_laid = layout_docx(make_doc(
        vec![lead, spilled, fn_spilled],
        section(250.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(spilled_laid.pages.len() >= 2);
    let sfn = spilled_laid
        .document
        .notes()
        .next()
        .ok_or("missing spilled fn")?
        .0;
    let sfn_page = sfn.page.ok_or("missing spilled fn page")?;
    let sfn_top = sfn.bbox.ok_or("missing spilled fn bbox")?.y0;
    for run in &spilled_laid.pages[(sfn_page - 1) as usize].runs {
        if !run.text.starts_with("[Footnote") && !run.text.contains("Spilled") {
            assert!(run.bbox.y1 <= sfn_top + 0.01);
        }
    }

    let tbl = Block {
        id: ObjectId::new("tbl", DIGEST, "tbl/ovfn")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[ov]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 1,
            header_rows: 0,
            cells: vec![cell(0, 0, "TableRow", None)?],
            column_widths_pt: Some(vec![200.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let huge_tbl_fn = Block {
        id: ObjectId::new("note", DIGEST, "fn/tbl_huge")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/footnotes.xml::footnote[tbl_huge]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "2".to_owned(),
            text: (0..40)
                .map(|i| format!("Overflow row note {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            anchor_path: Some(tbl.source.path.clone()),
        }),
    };
    let ov_tbl = layout_docx(make_doc(
        vec![tbl, huge_tbl_fn],
        section(260.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(
        ov_tbl
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FOOTNOTE_OVERFLOW")
    );
    Ok(())
}

#[test]
fn rich_caps_expansion_mixed_script_run_and_cell_floating_preserve_metrics() -> TestResult {
    let mut caps_p = para(1, "straßeok", ParagraphFormat::default(), false)?;
    caps_p.inline_runs = vec![
        docsight_core::InlineRun {
            text: "straße".to_owned(),
            format: docsight_core::RunFormat {
                caps: Some(true),
                font_size_pt: Some(12.0),
                ..Default::default()
            },
            source: SourceSpan::new("r1"),
        },
        docsight_core::InlineRun {
            text: "ok".to_owned(),
            format: docsight_core::RunFormat {
                font_size_pt: Some(12.0),
                ..Default::default()
            },
            source: SourceSpan::new("r2"),
        },
    ];
    let caps_laid = layout_docx(make_doc(
        vec![caps_p],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let first_run = caps_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text == "STRASSE")
        .ok_or("missing STRASSE")?;
    let second_run = caps_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text == "ok")
        .ok_or("missing ok")?;
    assert!((second_run.bbox.x0 - first_run.bbox.x1).abs() < 0.05);

    let mut mixed_p = para(2, "Hello שלום", ParagraphFormat::default(), false)?;
    mixed_p.inline_runs = vec![docsight_core::InlineRun {
        text: "Hello שלום".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Liberation Sans".to_owned()),
            font_family_cs: Some("Liberation Mono".to_owned()),
            font_size_pt: Some(10.0),
            font_size_cs_pt: Some(14.0),
            ..Default::default()
        },
        source: SourceSpan::new("r1"),
    }];
    let mixed_laid = layout_docx(make_doc(
        vec![mixed_p],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let latin_seg = mixed_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text.contains("Hello"))
        .ok_or("missing latin seg")?;
    let rtl_seg = mixed_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.rtl)
        .ok_or("missing rtl seg")?;
    assert_eq!(latin_seg.font_family, "DejaVu Sans");
    assert_eq!(latin_seg.font_size, 10.0);
    assert_eq!(rtl_seg.font_family, "Liberation Mono");
    assert_eq!(rtl_seg.font_size, 14.0);

    let res = Resource {
        id: ObjectId::new("res", DIGEST, "word/media/cell_float.png")?,
        kind: ResourceKind::Image,
        name: "rCellFloat".to_owned(),
        target: "word/media/cell_float.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        content_sha256: None,
    };
    let fig = Block {
        id: ObjectId::new("fig", DIGEST, "fig/cell_fixed")?,
        kind: BlockKind::Figure,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::cell_fig"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(FigureBlock {
            alt_text: None,
            caption: None,
            resource_id: Some("rCellFloat".to_owned()),
            width_pt: Some(20.0),
            height_pt: Some(20.0),
            floating: Some(FloatingAnchor {
                offset_x_pt: 18.0,
                offset_y_pt: 22.0,
                wrap: FloatingWrap::Square,
                horizontal_from: Some("page".to_owned()),
                vertical_from: Some("page".to_owned()),
            }),
        }),
    };
    let tbl = Block {
        id: ObjectId::new("tbl", DIGEST, "tbl/cell_fig")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[cf]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 2,
            header_rows: 0,
            cells: vec![
                cell(0, 0, "Left", None)?,
                TableCell {
                    id: ObjectId::new("cell", DIGEST, "cell/fig")?,
                    row: 0,
                    column: 1,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: CellFormat::default(),
                    text: String::new(),
                    blocks: vec![fig],
                    source: SourceSpan::new("cell[cf]"),
                },
            ],
            column_widths_pt: Some(vec![120.0, 120.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let tbl_laid = layout_docx(make_doc(
        vec![tbl],
        section(300.0, 1, None, None),
        vec![res],
        Vec::new(),
    ))?;
    assert!((tbl_laid.pages[0].images[0].rect.x0 - 18.0).abs() < 0.01);
    assert!(
        tbl_laid
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FLOATING_WRAP_APPROXIMATED")
    );
    Ok(())
}

#[test]
fn external_font_dir_layout_is_deterministic_with_fingerprint() -> TestResult {
    let dir = std::env::temp_dir().join(format!("docsight_layout_fonts_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let src_font = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../docsight-fonts/assets/LiberationSans-Regular.ttf");
    let copy_result = std::fs::copy(&src_font, dir.join("LiberationSans-Regular.ttf"));
    let run = (|| -> TestResult {
        copy_result?;
        let fonts = docsight_fonts::FontBook::normalized_with_dir(&dir)?;
        assert!(fonts.has_external_fonts());
        assert_ne!(
            fonts.fingerprint(),
            docsight_fonts::FontBook::normalized()?.fingerprint()
        );
        let p = para(1, "Hello שלום", ParagraphFormat::default(), false)?;
        let doc = make_doc(
            vec![p],
            section(300.0, 1, None, None),
            Vec::new(),
            Vec::new(),
        );
        let first = docsight_layout::layout_docx_with_fonts(doc.clone(), &fonts)?;
        let second = docsight_layout::layout_docx_with_fonts(doc, &fonts)?;
        assert_eq!(first.pages, second.pages);
        assert_eq!(first.fonts.fingerprint(), fonts.fingerprint());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    run
}

#[test]
fn bidi_logical_widths_header_alt_font_margin_float_comment_and_widow_rewind() -> TestResult {
    let mut mixed = para(1, "Hello שלום 123", ParagraphFormat::default(), false)?;
    mixed.inline_runs = vec![docsight_core::InlineRun {
        text: "Hello שלום 123".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Liberation Sans".to_owned()),
            font_family_cs: Some("Liberation Mono".to_owned()),
            font_size_pt: Some(10.0),
            font_size_cs_pt: Some(18.0),
            ..Default::default()
        },
        source: SourceSpan::new("r1"),
    }];
    let mixed_laid = layout_docx(make_doc(
        vec![mixed],
        section(300.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let runs = &mixed_laid.pages[0].runs;
    let digit_run = runs
        .iter()
        .find(|r| r.text.contains("123"))
        .ok_or("missing 123")?;
    let hebrew_run = runs.iter().find(|r| r.rtl).ok_or("missing rtl")?;
    assert_eq!(digit_run.font_size, 10.0);
    assert_eq!(hebrew_run.font_size, 18.0);
    assert!(digit_run.bbox.x0 < hebrew_run.bbox.x0);
    let mut narrow_mixed = para(2, "שלום 1234567890", ParagraphFormat::default(), false)?;
    narrow_mixed.inline_runs = vec![docsight_core::InlineRun {
        text: "שלום 1234567890".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Liberation Sans".to_owned()),
            font_family_cs: Some("Liberation Mono".to_owned()),
            font_size_pt: Some(10.0),
            font_size_cs_pt: Some(20.0),
            ..Default::default()
        },
        source: SourceSpan::new("r2"),
    }];
    let narrow_sec = Section {
        page_width_pt: Some(210.0),
        margin_left_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        ..section(300.0, 1, None, None)
    };
    let narrow_laid = layout_docx(make_doc(
        vec![narrow_mixed],
        narrow_sec,
        Vec::new(),
        Vec::new(),
    ))?;
    let first_line_y = narrow_laid.pages[0]
        .runs
        .iter()
        .map(|r| r.bbox.y0)
        .fold(f32::INFINITY, f32::min);
    let first_line_rtl = narrow_laid.pages[0]
        .runs
        .iter()
        .find(|r| (r.bbox.y0 - first_line_y).abs() < 0.01 && r.rtl)
        .ok_or("missing first-line rtl")?;
    assert_eq!(first_line_rtl.font_size, 20.0);
    let second_line_digits = narrow_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.bbox.y0 > first_line_y + 1.0 && r.text.contains("1234567890"))
        .ok_or("expected logical wrap moving 1234567890 to second line")?;
    assert_eq!(second_line_digits.font_size, 10.0);

    let mut hdr_p = para(1, "HeaderAlt", ParagraphFormat::default(), false)?;
    hdr_p.inline_runs = vec![docsight_core::InlineRun {
        text: "HeaderAlt".to_owned(),
        format: docsight_core::RunFormat {
            font_family: Some("Missing Header Font".to_owned()),
            ..Default::default()
        },
        source: SourceSpan::new("hr1"),
    }];
    let mut hdr_sec = section(300.0, 1, None, None);
    hdr_sec
        .headers_footers
        .push(docsight_core::SectionHeaderFooter {
            kind: docsight_core::HeaderFooterKind::Header,
            variant: docsight_core::HeaderFooterVariant::Default,
            part: "word/header1.xml".to_owned(),
            text: "HeaderAlt".to_owned(),
            inherited: false,
            blocks: vec![hdr_p],
            watermarks: Vec::new(),
        });
    let mut hdr_doc = make_doc(
        vec![para(2, "Body", ParagraphFormat::default(), false)?],
        hdr_sec,
        Vec::new(),
        Vec::new(),
    );
    hdr_doc.font_table.push(docsight_core::FontDeclaration {
        name: "Missing Header Font".to_owned(),
        alt_name: Some("Liberation Serif".to_owned()),
        ..Default::default()
    });
    let hdr_laid = layout_docx(hdr_doc)?;
    let hdr_run = hdr_laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text == "HeaderAlt")
        .ok_or("missing header run")?;
    assert_eq!(hdr_run.font_family, "Liberation Serif");
    assert!(
        hdr_laid
            .document
            .warnings
            .iter()
            .any(|w| w.code == "DOCX_FONT_ALT_NAME_USED")
    );

    let res = Resource {
        id: ObjectId::new("res", DIGEST, "word/media/margin_float.png")?,
        kind: ResourceKind::Image,
        name: "rMarginFloat".to_owned(),
        target: "word/media/margin_float.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        content_sha256: None,
    };
    let margin_fig = Block {
        id: ObjectId::new("fig", DIGEST, "fig/cell_margin")?,
        kind: BlockKind::Figure,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::cell_margin_fig"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(FigureBlock {
            alt_text: None,
            caption: None,
            resource_id: Some("rMarginFloat".to_owned()),
            width_pt: Some(20.0),
            height_pt: Some(20.0),
            floating: Some(FloatingAnchor {
                offset_x_pt: 18.0,
                offset_y_pt: 22.0,
                wrap: FloatingWrap::Square,
                horizontal_from: Some("margin".to_owned()),
                vertical_from: Some("page".to_owned()),
            }),
        }),
    };
    let cell_p = para(1, "Commented cell", ParagraphFormat::default(), false)?;
    let cell_p_path = cell_p.source.path.clone();
    let tbl = Block {
        id: ObjectId::new("tbl", DIGEST, "tbl/margin_fig")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[mf]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 2,
            header_rows: 0,
            cells: vec![
                cell(0, 0, "Left", None)?,
                TableCell {
                    id: ObjectId::new("cell", DIGEST, "cell/mf")?,
                    row: 0,
                    column: 1,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: CellFormat::default(),
                    text: "Commented cell".to_owned(),
                    blocks: vec![cell_p, margin_fig],
                    source: SourceSpan::new("cell[mf]"),
                },
            ],
            column_widths_pt: Some(vec![120.0, 120.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let mut tbl_doc = make_doc(
        vec![tbl],
        section(300.0, 1, None, None),
        vec![res],
        Vec::new(),
    );
    tbl_doc.comments.push(docsight_core::Comment {
        id: ObjectId::new("comment", DIGEST, "cmt/cell")?,
        author: Some("Reviewer".to_owned()),
        date: None,
        text: "Note in cell".to_owned(),
        page: None,
        anchor_path: Some(cell_p_path),
        source: SourceSpan::new("/word/comments.xml::comment[1]"),
    });
    let tbl_laid = layout_docx(tbl_doc)?;
    assert!((tbl_laid.pages[0].images[0].rect.x0 - (72.0 + 18.0)).abs() < 0.01);
    assert_eq!(tbl_laid.document.comments[0].page, Some(1));

    let lead = para(1, "L1\nL2\nL3\nL4\nL5", ParagraphFormat::default(), false)?;
    let mut widow_p = para(2, "W1\nW2\nW3", ParagraphFormat::default(), false)?;
    widow_p.flags.widow_control = true;
    widow_p.source.path = "/word/document.xml::body/p[widow]".to_owned();
    let widow_fn = Block {
        id: ObjectId::new("note", DIGEST, "fn/widow")?,
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 3,
        source: SourceSpan::new("/word/footnotes.xml::footnote[w]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: NoteKind::Footnote,
            note_id: "9".to_owned(),
            text: "Widow footnote".to_owned(),
            anchor_path: Some(widow_p.source.path.clone()),
        }),
    };
    let widow_laid = layout_docx(make_doc(
        vec![lead, widow_p, widow_fn],
        section(255.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    let wfn = widow_laid
        .document
        .notes()
        .next()
        .ok_or("missing widow fn")?
        .0;
    let wfn_page = wfn.page.ok_or("missing widow fn page")?;
    let wfn_top = wfn.bbox.ok_or("missing widow fn bbox")?.y0;
    for run in &widow_laid.pages[(wfn_page - 1) as usize].runs {
        if !run.text.starts_with("[Footnote") && !run.text.contains("Widow") {
            assert!(run.bbox.y1 <= wfn_top + 0.01);
        }
    }
    Ok(())
}

#[test]
fn multi_row_repeating_table_header_does_not_orphan_or_duplicate() -> TestResult {
    let lead = para(
        1,
        "Lead line one\nLead line two\nLead line three\nLead line four\nLead line five",
        ParagraphFormat {
            line_height_pt: Some(15.0),
            exact_line_height: true,
            space_after_pt: Some(0.0),
            ..Default::default()
        },
        false,
    )?;
    let mut cells = vec![cell(0, 0, "Header A", None)?, cell(1, 0, "Header B", None)?];
    for row in 2..7_u32 {
        cells.push(cell(row, 0, &format!("Body {}", row - 1), None)?);
    }
    let table_block = Block {
        id: ObjectId::new("tbl", DIGEST, "/word/document.xml::body/tbl[multi_hdr]")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/document.xml::body/tbl[multi_hdr]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 7,
            columns: 1,
            header_rows: 2,
            cells,
            column_widths_pt: Some(vec![200.0]),
            row_heights_pt: vec![
                Some(RowHeight {
                    height_pt: 24.0,
                    exact: true,
                });
                7
            ],
            cant_split_rows: vec![0, 1, 2, 3, 4, 5, 6],
            detector: None,
        }),
    };
    let laid = layout_docx(make_doc(
        vec![lead, table_block],
        section(250.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert!(canonical_violations(&laid.document).is_empty());
    assert!(laid.pages.len() >= 3);
    assert!(
        !laid.pages[0]
            .runs
            .iter()
            .any(|run| run.text == "Header A" || run.text == "Header B"),
        "multi-row header must not orphan or split onto page 1"
    );
    for page in &laid.pages[1..] {
        let count_a = page.runs.iter().filter(|r| r.text == "Header A").count();
        let count_b = page.runs.iter().filter(|r| r.text == "Header B").count();
        assert_eq!(count_a, 1, "page {} Header A count", page.number);
        assert_eq!(count_b, 1, "page {} Header B count", page.number);
        let max_y = page
            .runs
            .iter()
            .map(|run| run.bbox.y1)
            .fold(0.0_f32, f32::max);
        assert!(
            max_y <= page.height_pt - 72.0 + 0.5,
            "page {} overflowed bottom margin: {max_y}",
            page.number
        );
    }
    Ok(())
}

#[test]
fn shape_layout_rejects_non_finite_paint_and_clips_exact_table_row_and_keeps_margin_float()
-> TestResult {
    let invalid_shape = Block {
        id: ObjectId::new("shape", DIGEST, "/word/document.xml::body/shape[1]")?,
        kind: BlockKind::Shape,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/shape[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Shape(docsight_core::ShapeBlock {
            shape_type: "roundRect".to_owned(),
            label: None,
            width_pt: Some(60.0),
            height_pt: Some(30.0),
            fill_argb: Some(0xFFDD_EEFF),
            stroke_argb: Some(0xFF00_0000),
            stroke_width_pt: Some(f32::INFINITY),
            corner_radius_pt: Some(4.0),
            floating: None,
            blocks: Vec::new(),
        }),
    };
    assert!(
        layout_docx(make_doc(
            vec![invalid_shape],
            section(400.0, 1, None, None),
            Vec::new(),
            Vec::new(),
        ))
        .is_err()
    );

    let tall_shape = Block {
        id: ObjectId::new(
            "shape",
            DIGEST,
            "/word/document.xml::body/tbl[1]/r0c0/shape[1]",
        )?,
        kind: BlockKind::Shape,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]/r0c0/shape[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Shape(docsight_core::ShapeBlock {
            shape_type: "rect".to_owned(),
            label: None,
            width_pt: Some(40.0),
            height_pt: Some(80.0),
            fill_argb: Some(0xFFCC_DDFF),
            stroke_argb: Some(0xFF11_2233),
            stroke_width_pt: Some(1.0),
            corner_radius_pt: None,
            floating: None,
            blocks: Vec::new(),
        }),
    };
    let float_child = para(1, "Floating Box Text", ParagraphFormat::default(), false)?;
    let margin_float_shape = Block {
        id: ObjectId::new(
            "shape",
            DIGEST,
            "/word/document.xml::body/tbl[1]/r0c1/shape[1]",
        )?,
        kind: BlockKind::Shape,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]/r0c1/shape[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Shape(docsight_core::ShapeBlock {
            shape_type: "ellipse".to_owned(),
            label: None,
            width_pt: Some(120.0),
            height_pt: Some(40.0),
            fill_argb: Some(0xFFEE_99AA),
            stroke_argb: None,
            stroke_width_pt: None,
            corner_radius_pt: None,
            floating: Some(docsight_core::FloatingAnchor {
                offset_x_pt: 10.0,
                offset_y_pt: 5.0,
                wrap: docsight_core::FloatingWrap::None,
                horizontal_from: Some("page".to_owned()),
                vertical_from: Some("page".to_owned()),
            }),
            blocks: vec![float_child],
        }),
    };
    let table_block = Block {
        id: ObjectId::new("tbl", DIGEST, "/word/document.xml::body/tbl[1]")?,
        kind: BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 1,
            columns: 2,
            header_rows: 0,
            cells: vec![
                TableCell {
                    id: ObjectId::new("cell", DIGEST, "/word/document.xml::body/tbl[1]/r0c0")?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: CellFormat::default(),
                    text: String::new(),
                    blocks: vec![tall_shape],
                    source: SourceSpan::new("/word/document.xml::body/tbl[1]/r0c0"),
                },
                TableCell {
                    id: ObjectId::new("cell", DIGEST, "/word/document.xml::body/tbl[1]/r0c1")?,
                    row: 0,
                    column: 1,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: CellFormat::default(),
                    text: String::new(),
                    blocks: vec![margin_float_shape],
                    source: SourceSpan::new("/word/document.xml::body/tbl[1]/r0c1"),
                },
            ],
            column_widths_pt: Some(vec![120.0, 120.0]),
            row_heights_pt: vec![Some(RowHeight {
                height_pt: 25.0,
                exact: true,
            })],
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };
    let laid = layout_docx(make_doc(
        vec![table_block],
        section(400.0, 1, None, None),
        Vec::new(),
        Vec::new(),
    ))?;
    assert_eq!(laid.pages[0].shapes.len(), 2);
    let rect_shape = laid.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == docsight_layout::ShapeGeometryKind::Rect)
        .ok_or("clipped table shape missing")?;
    assert!(rect_shape.rect.height() <= 25.0 + 0.01);
    let float_shape = laid.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == docsight_layout::ShapeGeometryKind::Ellipse)
        .ok_or("floating page shape missing")?;
    assert!((float_shape.rect.x0 - 10.0).abs() < 0.01);
    assert!((float_shape.rect.y0 - 5.0).abs() < 0.01);
    let float_run = laid.pages[0]
        .runs
        .iter()
        .find(|r| r.text.contains("Floating Box Text"))
        .ok_or("floating textbox run missing")?;
    assert!(
        float_run.bbox.x0 >= float_shape.rect.x0 && float_run.bbox.x1 <= float_shape.rect.x1 + 0.5
    );
    assert!(
        float_run.bbox.y0 >= float_shape.rect.y0 && float_run.bbox.y1 <= float_shape.rect.y1 + 0.5
    );
    Ok(())
}
