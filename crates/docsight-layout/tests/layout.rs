use docsight_core::{
    Block, BlockContent, Document, DocumentFormat, DocumentMetadata, HeadingBlock, LayoutFlags,
    ObjectId, ParagraphBlock, Section, SourceSpan, TableBlock, TableCell,
};
use docsight_layout::{layout_docx, text_width, wrap_text};

const DIGEST: &str = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

fn dummy_document(mut blocks: Vec<Block>, section: Option<Section>) -> Document {
    for block in &mut blocks {
        if let BlockContent::Table(table) = &mut block.content {
            for cell in &mut table.cells {
                let mut paragraph = paragraph_block(1, &cell.text, LayoutFlags::default());
                paragraph.source = SourceSpan::new(format!("{}/p[1]", cell.source.path));
                paragraph.id =
                    ObjectId::new("p", DIGEST, &paragraph.source.path).unwrap_or(ObjectId::EMPTY);
                cell.blocks = vec![paragraph];
            }
        }
    }
    let mut section = section.unwrap_or_else(letter_section);
    for entry in &mut section.headers_footers {
        let mut block = paragraph_block(1, &entry.text, LayoutFlags::default());
        block.source = SourceSpan::new(entry.part.clone());
        block.id = ObjectId::new("hp", DIGEST, &entry.part).unwrap_or(ObjectId::EMPTY);
        entry.blocks = vec![block];
    }
    Document {
        version: docsight_core::IrVersion::current(),
        id: "doc_1234567890ab".to_owned(),
        sha256: DIGEST.to_owned(),
        format: DocumentFormat::Docx,
        size_bytes: 100,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![section],
        pages: Vec::new(),
        blocks,
        resources: Vec::new(),
        links: Vec::new(),
        comments: Vec::new(),
        tracked_changes: docsight_core::TrackedChanges::default(),
        warnings: Vec::new(),
        outlines: Vec::new(),
        page_labels: Vec::new(),
        structure_tree: Vec::new(),
        form_fields: Vec::new(),
        xmp_metadata: None,
        attachments: Vec::new(),
        bookmarks: Vec::new(),
        font_table: Vec::new(),
        custom_xml_parts: Vec::new(),
    }
}

fn letter_section() -> Section {
    Section {
        id: ObjectId::new("sect", DIGEST, "/word/document.xml::body/sectPr[1]")
            .unwrap_or(ObjectId::EMPTY),
        section_index: 1,
        page_width_pt: Some(612.0),
        page_height_pt: Some(792.0),
        margin_top_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        margin_bottom_pt: Some(72.0),
        margin_left_pt: Some(72.0),
        header_text: None,
        footer_text: None,
        start: docsight_core::SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: false,
        header_distance_pt: None,
        footer_distance_pt: None,
        columns: 1,
        column_spacing_pt: None,
        column_widths_pt: None,
        column_spacings_pt: None,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: Vec::new(),
        last_block_id: None,
    }
}

#[test]
fn wraps_text_deterministically() -> Result<(), Box<dyn std::error::Error>> {
    let text = "The quick brown fox jumps over the lazy dog";
    let lines = wrap_text(text, 11.0, 100.0)?;
    assert!(lines.len() > 1);
    let combined = lines.concat();
    assert_eq!(combined, text);

    let short_lines = wrap_text("hello", 11.0, 200.0)?;
    assert_eq!(short_lines, vec!["hello"]);
    assert!(text_width("W", 10.0)? > text_width("i", 10.0)?);
    Ok(())
}

#[test]
fn paginates_paragraphs_and_computes_deterministic_geometry()
-> Result<(), Box<dyn std::error::Error>> {
    let b1 = Block {
        id: ObjectId::new("h", DIGEST, "/word/document.xml::body/p[1]").unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Heading,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/p[1]"),
        confidence: 1.0,
        flags: Default::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Heading(HeadingBlock {
            level: 1,
            text: "Document Title".to_owned(),
            style_id: None,
        }),
    };
    let b2 = Block {
        id: ObjectId::new("p", DIGEST, "/word/document.xml::body/p[2]").unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/document.xml::body/p[2]"),
        confidence: 1.0,
        flags: Default::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: "This is a sample paragraph describing the deterministic layout implementation."
                .to_owned(),
            style_id: None,
        }),
    };
    let section = Section {
        id: ObjectId::new("sect", DIGEST, "/word/document.xml::body/sectPr[1]")
            .unwrap_or(ObjectId::EMPTY),
        section_index: 1,
        page_width_pt: Some(612.0),
        page_height_pt: Some(792.0),
        margin_top_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        margin_bottom_pt: Some(72.0),
        margin_left_pt: Some(72.0),
        header_text: None,
        footer_text: None,
        start: docsight_core::SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: false,
        header_distance_pt: None,
        footer_distance_pt: None,
        columns: 1,
        column_spacing_pt: None,
        column_widths_pt: None,
        column_spacings_pt: None,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: Vec::new(),
        last_block_id: None,
    };

    let doc = dummy_document(vec![b1, b2], Some(section));
    let laid_out = layout_docx(doc)?;

    assert_eq!(laid_out.pages.len(), 1);
    assert_eq!(laid_out.document.pages.len(), 1);

    let page1 = &laid_out.document.pages[0];
    assert_eq!(page1.number, 1);
    assert_eq!(page1.width_pt, 612.0);
    assert_eq!(page1.height_pt, 792.0);
    assert_eq!(page1.block_ids.len(), 2);

    let blk1 = &laid_out.document.blocks[0];
    assert_eq!(blk1.page, Some(1));
    let bbox1 = blk1.bbox.ok_or("missing bbox 1")?;
    assert_eq!(bbox1.x0, 72.0);
    assert!(bbox1.y0 >= 72.0);
    assert!(bbox1.y1 > bbox1.y0);

    let blk2 = &laid_out.document.blocks[1];
    assert_eq!(blk2.page, Some(1));
    let bbox2 = blk2.bbox.ok_or("missing bbox 2")?;
    assert_eq!(bbox2.x0, 72.0);
    assert!(bbox2.y0 >= bbox1.y1);

    assert!(!laid_out.pages[0].runs.is_empty());
    Ok(())
}

#[test]
fn paginates_large_content_into_multiple_pages() -> Result<(), Box<dyn std::error::Error>> {
    let mut blocks = Vec::new();
    for i in 1..=50 {
        blocks.push(Block {
            id: ObjectId::new("p", DIGEST, &format!("/word/document.xml::body/p[{i}]")).unwrap_or(ObjectId::EMPTY),
            kind: docsight_core::BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: i,
            source: SourceSpan::new(format!("/word/document.xml::body/p[{i}]")),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: format!("Paragraph {i}: This is substantial content to fill space on the page and force deterministic pagination breaks."),
                style_id: None,
            }),
        });
    }

    let section = Section {
        id: ObjectId::new("sect", DIGEST, "/word/document.xml::body/sectPr[1]")
            .unwrap_or(ObjectId::EMPTY),
        section_index: 1,
        page_width_pt: Some(612.0),
        page_height_pt: Some(400.0),
        margin_top_pt: Some(50.0),
        margin_right_pt: Some(50.0),
        margin_bottom_pt: Some(50.0),
        margin_left_pt: Some(50.0),
        header_text: None,
        footer_text: None,
        start: docsight_core::SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: false,
        header_distance_pt: None,
        footer_distance_pt: None,
        columns: 1,
        column_spacing_pt: None,
        column_widths_pt: None,
        column_spacings_pt: None,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: Vec::new(),
        last_block_id: None,
    };

    let doc = dummy_document(blocks, Some(section));
    let laid_out = layout_docx(doc)?;

    assert!(laid_out.pages.len() > 1);
    assert_eq!(laid_out.document.pages.len(), laid_out.pages.len());
    for (i, p) in laid_out.document.pages.iter().enumerate() {
        assert_eq!(p.number, (i + 1) as u32);
        assert!(!p.block_ids.is_empty());
    }
    Ok(())
}

#[test]
fn lays_out_tables_with_cells_and_borders() -> Result<(), Box<dyn std::error::Error>> {
    let mut cells = vec![
        TableCell {
            id: ObjectId::new("c", DIGEST, "c1").unwrap_or(ObjectId::EMPTY),
            row: 0,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: "Header A".to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new("c1"),
        },
        TableCell {
            id: ObjectId::new("c", DIGEST, "c2").unwrap_or(ObjectId::EMPTY),
            row: 0,
            column: 1,
            row_span: 1,
            column_span: 1,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: "Header B".to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new("c2"),
        },
        TableCell {
            id: ObjectId::new("c", DIGEST, "c3").unwrap_or(ObjectId::EMPTY),
            row: 1,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: "Data 1".to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new("c3"),
        },
        TableCell {
            id: ObjectId::new("c", DIGEST, "c4").unwrap_or(ObjectId::EMPTY),
            row: 1,
            column: 1,
            row_span: 1,
            column_span: 1,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: "Data 2".to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new("c4"),
        },
    ];
    for cell in &mut cells {
        cell.format.borders = [Some(docsight_core::CellBorder {
            width_pt: 1.0,
            color_argb: 0xff000000,
        }); 4];
    }
    let tbl_block = Block {
        id: ObjectId::new("tbl", DIGEST, "/word/document.xml::body/tbl[1]")
            .unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
        confidence: 1.0,
        flags: Default::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 1,
            cells,
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    };

    let doc = dummy_document(vec![tbl_block], None);
    let laid_out = layout_docx(doc)?;

    assert_eq!(laid_out.pages.len(), 1);
    let laid_table = match &laid_out.document.blocks[0].content {
        BlockContent::Table(t) => t,
        _ => return Err("expected table".into()),
    };
    for cell in &laid_table.cells {
        assert!(cell.bbox.is_some());
    }
    assert_eq!(laid_out.pages[0].fills.len(), 16);
    Ok(())
}

#[test]
fn lays_out_figures_notes_headers_and_footers() -> Result<(), Box<dyn std::error::Error>> {
    let fig_block = Block {
        id: ObjectId::new("fig", DIGEST, "/word/document.xml::fig[1]").unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Figure,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new("/word/document.xml::fig[1]"),
        confidence: 1.0,
        flags: Default::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(docsight_core::FigureBlock {
            alt_text: Some("Chart Diagram".to_owned()),
            caption: None,
            resource_id: Some("rId1".to_owned()),
            width_pt: Some(300.0),
            height_pt: Some(150.0),
            floating: None,
        }),
    };

    let note_block = Block {
        id: ObjectId::new("fn", DIGEST, "/word/footnotes.xml::fn[1]").unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new("/word/footnotes.xml::fn[1]"),
        confidence: 1.0,
        flags: Default::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(docsight_core::NoteBlock {
            kind: docsight_core::NoteKind::Footnote,
            note_id: "1".to_owned(),
            text: "Footnote explanation text.".to_owned(),
            anchor_path: None,
        }),
    };

    let section = Section {
        id: ObjectId::new("sect", DIGEST, "/word/document.xml::body/sectPr[1]")
            .unwrap_or(ObjectId::EMPTY),
        section_index: 1,
        page_width_pt: Some(612.0),
        page_height_pt: Some(792.0),
        margin_top_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        margin_bottom_pt: Some(72.0),
        margin_left_pt: Some(72.0),
        header_text: Some("Top Header".to_owned()),
        footer_text: Some("Bottom Page [PAGE]".to_owned()),
        start: docsight_core::SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: false,
        header_distance_pt: None,
        footer_distance_pt: None,
        columns: 1,
        column_spacing_pt: None,
        column_widths_pt: None,
        column_spacings_pt: None,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: vec![
            docsight_core::SectionHeaderFooter {
                kind: docsight_core::HeaderFooterKind::Header,
                variant: docsight_core::HeaderFooterVariant::Default,
                part: "/word/header1.xml".to_owned(),
                text: "Top Header".to_owned(),
                inherited: false,
                blocks: Vec::new(),
                watermarks: Vec::new(),
            },
            docsight_core::SectionHeaderFooter {
                kind: docsight_core::HeaderFooterKind::Footer,
                variant: docsight_core::HeaderFooterVariant::Default,
                part: "/word/footer1.xml".to_owned(),
                text: "Bottom Page [PAGE]".to_owned(),
                inherited: false,
                blocks: Vec::new(),
                watermarks: Vec::new(),
            },
        ],
        last_block_id: None,
    };

    let mut doc = dummy_document(vec![fig_block, note_block], Some(section));
    doc.resources.push(docsight_core::Resource {
        id: ObjectId::new("img", DIGEST, "media/figure.png").unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::ResourceKind::Image,
        name: "rId1".to_owned(),
        target: "media/figure.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        content_sha256: None,
    });
    doc.links.push(docsight_core::Hyperlink {
        id: ObjectId::new("lnk", DIGEST, "link[1]").unwrap_or(ObjectId::EMPTY),
        text: "Footnote explanation".to_owned(),
        target: "https://example.com".to_owned(),
        is_external: true,
        page: None,
        bbox: None,
        anchor_path: Some("/word/document.xml::fig[1]".to_owned()),
        source: SourceSpan::new("link[1]"),
    });

    let laid_out = layout_docx(doc)?;

    assert_eq!(laid_out.pages.len(), 1);
    assert_eq!(laid_out.document.pages.len(), 1);
    let page = &laid_out.document.pages[0];
    assert_eq!(page.overlays.len(), 2);
    assert_eq!(page.overlays[0].kind, docsight_core::OverlayKind::Header);
    assert_eq!(page.overlays[0].text, "Top Header");
    assert_eq!(page.overlays[1].kind, docsight_core::OverlayKind::Footer);
    assert_eq!(page.overlays[1].text, "Bottom Page 1");
    assert_eq!(page.overlays[0].source.path, "/word/header1.xml");
    assert_eq!(page.overlays[1].source.path, "/word/footer1.xml");

    assert!(laid_out.document.blocks[0].bbox.is_some());
    assert_eq!(laid_out.document.blocks[0].page, Some(1));
    assert!(laid_out.document.blocks[1].bbox.is_some());
    assert_eq!(laid_out.document.blocks[1].page, Some(1));

    assert_eq!(laid_out.document.links[0].page, Some(1));
    assert!(laid_out.pages[0].borders.is_empty());
    assert_eq!(laid_out.pages[0].images.len(), 1);

    Ok(())
}

fn paragraph_block(index: u32, text: &str, flags: LayoutFlags) -> Block {
    let source_path = format!("/word/document.xml::body/p[{index}]");
    Block {
        id: ObjectId::new("p", DIGEST, &source_path).unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: index,
        source: SourceSpan::new(source_path),
        confidence: 1.0,
        flags,
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: text.to_owned(),
            style_id: None,
        }),
    }
}

fn explicit_page_document(page_count: u32) -> Document {
    let blocks = (1..=page_count)
        .map(|index| {
            paragraph_block(
                index,
                "x",
                LayoutFlags {
                    page_break_before: index > 1,
                    ..Default::default()
                },
            )
        })
        .collect();
    dummy_document(blocks, None)
}

#[test]
fn enforces_layout_page_limit_at_boundary() -> Result<(), Box<dyn std::error::Error>> {
    let accepted = layout_docx(explicit_page_document(10_000))?;
    assert_eq!(accepted.pages.len(), 10_000);

    let default_expanded = layout_docx(explicit_page_document(10_001))?;
    assert_eq!(default_expanded.pages.len(), 10_001);

    let budget = docsight_core::ResourceBudget {
        max_pages: Some(10_000),
        ..docsight_core::ResourceBudget::default()
    };
    let error =
        match docsight_layout::layout_docx_with_budget(explicit_page_document(10_001), &budget) {
            Err(error) => error,
            Ok(_) => return Err(std::io::Error::other("layout page limit was not enforced").into()),
        };
    assert!(matches!(
        error,
        docsight_core::DocsightError::ResourceLimit { .. }
    ));
    Ok(())
}

#[test]
fn explicit_page_break_before_moves_block_to_next_page() -> Result<(), Box<dyn std::error::Error>> {
    let flags = LayoutFlags {
        page_break_before: true,
        ..Default::default()
    };
    let doc = dummy_document(
        vec![
            paragraph_block(1, "First page body text.", LayoutFlags::default()),
            paragraph_block(2, "Second page body text.", flags),
        ],
        None,
    );
    let laid_out = layout_docx(doc)?;
    assert_eq!(laid_out.pages.len(), 2);
    assert_eq!(laid_out.document.blocks[0].page, Some(1));
    assert_eq!(laid_out.document.blocks[1].page, Some(2));
    Ok(())
}

#[test]
fn break_after_flushes_the_current_page() -> Result<(), Box<dyn std::error::Error>> {
    let flags = LayoutFlags {
        break_after: true,
        ..Default::default()
    };
    let doc = dummy_document(
        vec![
            paragraph_block(1, "Before the explicit break.", flags),
            paragraph_block(2, "After the explicit break.", LayoutFlags::default()),
        ],
        None,
    );
    let laid_out = layout_docx(doc)?;
    assert_eq!(laid_out.pages.len(), 2);
    assert_eq!(laid_out.document.blocks[0].page, Some(1));
    assert_eq!(laid_out.document.blocks[1].page, Some(2));
    Ok(())
}

fn keep_document(heading_flags: LayoutFlags) -> Document {
    let mut section = letter_section();
    section.page_height_pt = Some(244.0);
    let mut blocks: Vec<Block> = (1..=4)
        .map(|index| paragraph_block(index, "Filler line.", LayoutFlags::default()))
        .collect();
    blocks.push(paragraph_block(5, "Heading kept with next", heading_flags));
    blocks.push(paragraph_block(
        6,
        "Follower body paragraph with enough words to wrap across several lines of the page body.",
        LayoutFlags::default(),
    ));
    dummy_document(blocks, Some(section))
}

#[test]
fn keep_with_next_moves_heading_with_its_follower() -> Result<(), Box<dyn std::error::Error>> {
    let free = layout_docx(keep_document(LayoutFlags::default()))?;
    assert_eq!(free.document.blocks[4].page, Some(1));

    let kept = layout_docx(keep_document(LayoutFlags {
        keep_with_next: true,
        ..Default::default()
    }))?;
    assert_eq!(kept.document.blocks[3].page, Some(1));
    assert_eq!(kept.document.blocks[4].page, Some(2));
    assert_eq!(kept.document.blocks[5].page, Some(2));
    Ok(())
}

#[test]
fn long_paragraph_continues_on_following_pages_instead_of_overflowing()
-> Result<(), Box<dyn std::error::Error>> {
    let huge = "overflow line of text ".repeat(2000);
    let doc = dummy_document(
        vec![paragraph_block(1, &huge, LayoutFlags::default())],
        None,
    );
    let laid_out = layout_docx(doc)?;
    assert!(laid_out.pages.len() > 1);
    let block = &laid_out.document.blocks[0];
    assert_eq!(block.page, Some(1));
    assert_eq!(block.continuations.len() + 1, laid_out.pages.len());
    assert!(
        !laid_out
            .document
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_BLOCK_TALLER_THAN_PAGE")
    );
    Ok(())
}

#[test]
fn table_taller_than_page_continues_without_overflow() -> Result<(), Box<dyn std::error::Error>> {
    let doc = dummy_document(vec![table_block(1, 80)], None);
    let laid_out = layout_docx(doc)?;
    assert!(laid_out.pages.len() > 1);
    assert!(!laid_out.document.blocks[0].continuations.is_empty());
    assert!(
        !laid_out
            .document
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_BLOCK_TALLER_THAN_PAGE")
    );
    for cell in match &laid_out.document.blocks[0].content {
        BlockContent::Table(table) => &table.cells,
        _ => return Err("expected table".into()),
    } {
        let page = laid_out
            .document
            .page(cell.page.ok_or("cell page")?)
            .ok_or("page")?;
        assert!(cell.bbox.ok_or("cell bbox")?.y1 <= page.height_pt - 72.0 + 0.001);
    }
    Ok(())
}

#[test]
fn tables_use_remaining_space_and_continue_between_rows() -> Result<(), Box<dyn std::error::Error>>
{
    let plain = layout_docx(dummy_document(
        vec![paragraph_block(
            1,
            "Single paragraph.",
            LayoutFlags::default(),
        )],
        None,
    ))?;
    assert!(
        !plain
            .document
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_PAGINATION_BLOCK_GRANULAR")
    );

    let filler = "filler text ".repeat(350);
    let moved = layout_docx(dummy_document(
        vec![
            paragraph_block(1, &filler, LayoutFlags::default()),
            table_block(2, 20),
        ],
        None,
    ))?;
    let table = &moved.document.blocks[1];
    assert_eq!(table.page, Some(1));
    assert!(!table.continuations.is_empty());
    assert!(
        !moved
            .document
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_PAGINATION_BLOCK_GRANULAR")
    );
    Ok(())
}

fn table_block(index: u32, rows: u32) -> Block {
    let source_path = format!("/word/document.xml::body/tbl[{index}]");
    let cells = (0..rows)
        .map(|row| TableCell {
            id: ObjectId::new("cell", DIGEST, &format!("{source_path}/tr[{row}]/tc[1]"))
                .unwrap_or(ObjectId::EMPTY),
            row,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: format!("row {row}"),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("{source_path}/tr[{row}]/tc[1]")),
        })
        .collect();
    Block {
        id: ObjectId::new("tbl", DIGEST, &source_path).unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Table,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: index,
        source: SourceSpan::new(source_path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Table(TableBlock {
            rows,
            columns: 1,
            header_rows: 0,
            cells,
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    }
}

fn formatted_paragraph(index: u32, text: &str, format: docsight_core::ParagraphFormat) -> Block {
    let mut block = paragraph_block(index, text, LayoutFlags::default());
    block.format = format;
    block
}

fn single_run(
    document: Document,
) -> Result<docsight_layout::TextRunLayout, Box<dyn std::error::Error>> {
    let laid_out = layout_docx(document)?;
    let page = laid_out.pages.first().ok_or("no page")?;
    Ok(page.runs.first().ok_or("no run")?.clone())
}

#[test]
fn centers_a_paragraph_inside_the_content_width() -> Result<(), Box<dyn std::error::Error>> {
    let plain = single_run(dummy_document(
        vec![formatted_paragraph(1, "Centered", Default::default())],
        None,
    ))?;
    let centered = single_run(dummy_document(
        vec![formatted_paragraph(
            1,
            "Centered",
            docsight_core::ParagraphFormat {
                alignment: Some(docsight_core::TextAlignment::Center),
                ..Default::default()
            },
        )],
        None,
    ))?;

    let width = plain.bbox.x1 - plain.bbox.x0;
    assert!((centered.bbox.x1 - centered.bbox.x0 - width).abs() < 0.01);
    assert!(
        centered.bbox.x0 > plain.bbox.x0,
        "a centered line must start to the right of a left-aligned one"
    );
    Ok(())
}

#[test]
fn right_aligns_a_paragraph_against_the_right_margin() -> Result<(), Box<dyn std::error::Error>> {
    let right_format = docsight_core::ParagraphFormat {
        alignment: Some(docsight_core::TextAlignment::Right),
        ..Default::default()
    };
    let short = single_run(dummy_document(
        vec![formatted_paragraph(1, "Right", right_format.clone())],
        None,
    ))?;
    let long = single_run(dummy_document(
        vec![formatted_paragraph(1, "A much longer line", right_format)],
        None,
    ))?;
    let plain = single_run(dummy_document(
        vec![formatted_paragraph(1, "Right", Default::default())],
        None,
    ))?;

    assert!(short.bbox.x1 > plain.bbox.x1);
    assert!(
        (short.bbox.x1 - long.bbox.x1).abs() < 0.01,
        "right-aligned lines of different lengths must share a right edge"
    );
    assert!(long.bbox.x0 < short.bbox.x0);
    Ok(())
}

#[test]
fn applies_left_indentation_to_the_line_origin() -> Result<(), Box<dyn std::error::Error>> {
    let indented = single_run(dummy_document(
        vec![formatted_paragraph(
            1,
            "Indented",
            docsight_core::ParagraphFormat {
                indent_left_pt: Some(36.0),
                ..Default::default()
            },
        )],
        None,
    ))?;
    let plain = single_run(dummy_document(
        vec![formatted_paragraph(1, "Indented", Default::default())],
        None,
    ))?;

    assert!((indented.bbox.x0 - plain.bbox.x0 - 36.0).abs() < 0.01);
    Ok(())
}

#[test]
fn applies_spacing_before_and_after_to_block_height() -> Result<(), Box<dyn std::error::Error>> {
    let plain = layout_docx(dummy_document(
        vec![formatted_paragraph(1, "Spaced", Default::default())],
        None,
    ))?;
    let spaced = layout_docx(dummy_document(
        vec![formatted_paragraph(
            1,
            "Spaced",
            docsight_core::ParagraphFormat {
                space_before_pt: Some(24.0),
                space_after_pt: Some(24.0),
                ..Default::default()
            },
        )],
        None,
    ))?;

    let plain_bbox = plain.document.blocks[0].bbox.ok_or("no geometry")?;
    let spaced_bbox = spaced.document.blocks[0].bbox.ok_or("no geometry")?;
    let plain_height = plain_bbox.y1 - plain_bbox.y0;
    let spaced_height = spaced_bbox.y1 - spaced_bbox.y0;

    assert!(
        (spaced_height - plain_height - 44.0).abs() < 0.01,
        "spacing must add 24pt before and replace the 4pt default after with 24pt"
    );
    Ok(())
}

#[test]
fn automatic_line_spacing_scales_the_line_height() -> Result<(), Box<dyn std::error::Error>> {
    let long = "word ".repeat(60);
    let single = layout_docx(dummy_document(
        vec![formatted_paragraph(1, &long, Default::default())],
        None,
    ))?;
    let double = layout_docx(dummy_document(
        vec![formatted_paragraph(
            1,
            &long,
            docsight_core::ParagraphFormat {
                line_spacing: Some(2.0),
                ..Default::default()
            },
        )],
        None,
    ))?;

    let single_bbox = single.document.blocks[0].bbox.ok_or("no geometry")?;
    let double_bbox = double.document.blocks[0].bbox.ok_or("no geometry")?;
    let single_height = single_bbox.y1 - single_bbox.y0 - 4.0;
    let double_height = double_bbox.y1 - double_bbox.y0 - 4.0;

    assert!(
        (double_height - single_height * 2.0).abs() < 0.01,
        "double line spacing must double the text height"
    );
    Ok(())
}

#[test]
fn layout_of_formatted_paragraphs_is_deterministic() -> Result<(), Box<dyn std::error::Error>> {
    let format = docsight_core::ParagraphFormat {
        alignment: Some(docsight_core::TextAlignment::Center),
        space_before_pt: Some(8.0),
        indent_left_pt: Some(24.0),
        line_spacing: Some(1.5),
        ..Default::default()
    };
    let first = layout_docx(dummy_document(
        vec![formatted_paragraph(1, "Stable", format.clone())],
        None,
    ))?;
    let second = layout_docx(dummy_document(
        vec![formatted_paragraph(1, "Stable", format)],
        None,
    ))?;

    assert_eq!(
        first.document.blocks[0].bbox,
        second.document.blocks[0].bbox
    );
    assert_eq!(first.pages[0].runs, second.pages[0].runs);
    Ok(())
}

#[test]
fn rich_text_inherits_heading_and_paragraph_styles_and_list_font_metrics()
-> Result<(), Box<dyn std::error::Error>> {
    let heading_path = "/word/document.xml::body/p[1]";
    let heading = Block {
        id: ObjectId::new("h", DIGEST, heading_path).unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Heading,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 1,
        source: SourceSpan::new(heading_path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: vec![docsight_core::InlineRun {
            text: "Title".to_owned(),
            format: Default::default(),
            source: SourceSpan::new(format!("{heading_path}/r[1]")),
        }],
        content: BlockContent::Heading(HeadingBlock {
            level: 1,
            text: "Title".to_owned(),
            style_id: Some("Heading1".to_owned()),
        }),
    };
    let styled_path = "/word/document.xml::body/p[2]";
    let styled_para = Block {
        id: ObjectId::new("p", DIGEST, styled_path).unwrap_or(ObjectId::EMPTY),
        kind: docsight_core::BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: 2,
        source: SourceSpan::new(styled_path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: docsight_core::ParagraphFormat {
            line_spacing: Some(-1.0),
            ..Default::default()
        },
        continuations: Vec::new(),
        inline_runs: vec![docsight_core::InlineRun {
            text: "Styled body".to_owned(),
            format: Default::default(),
            source: SourceSpan::new(format!("{styled_path}/r[1]")),
        }],
        content: BlockContent::Paragraph(ParagraphBlock {
            text: "Styled body".to_owned(),
            style_id: Some("BodyItalic".to_owned()),
        }),
    };
    let list_item = |style_id: &str| {
        let path = "/word/document.xml::body/p[3]";
        Block {
            id: ObjectId::new("li", DIGEST, path).unwrap_or(ObjectId::EMPTY),
            kind: docsight_core::BlockKind::ListItem,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 3,
            source: SourceSpan::new(path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::ListItem(docsight_core::ListItemBlock {
                numbering_id: Some("1".to_owned()),
                marker_format: None,
                level: 0,
                marker: Some("-".to_owned()),
                format: Some("bullet".to_owned()),
                pattern: Some("-".to_owned()),
                ordered: Some(false),
                text: "Wide item text".to_owned(),
                style_id: Some(style_id.to_owned()),
            }),
        }
    };
    let mut doc = dummy_document(vec![heading, styled_para, list_item("BoldList")], None);
    doc.styles = vec![
        docsight_core::Style {
            id: "BodyItalic".to_owned(),
            name: None,
            based_on: None,
            font_family: None,
            font_size_pt: Some(14.0),
            bold: Some(false),
            italic: Some(true),
        },
        docsight_core::Style {
            id: "BoldList".to_owned(),
            name: None,
            based_on: None,
            font_family: None,
            font_size_pt: Some(12.0),
            bold: Some(true),
            italic: Some(false),
        },
        docsight_core::Style {
            id: "RegularList".to_owned(),
            name: None,
            based_on: None,
            font_family: None,
            font_size_pt: Some(12.0),
            bold: Some(false),
            italic: Some(false),
        },
    ];
    let laid_out = layout_docx(doc)?;
    let title_run = laid_out.pages[0]
        .runs
        .iter()
        .find(|run| run.text == "Title")
        .ok_or("title run missing")?;
    assert_eq!(title_run.font_size, 16.0);
    assert!(title_run.bold);
    let body_run = laid_out.pages[0]
        .runs
        .iter()
        .find(|run| run.text == "Styled body")
        .ok_or("styled run missing")?;
    assert_eq!(body_run.font_size, 14.0);
    assert!(body_run.italic);
    assert!(body_run.bbox.height() > 12.0);
    let bold_list_run = laid_out.pages[0]
        .runs
        .iter()
        .find(|run| run.text == "Wide item text")
        .ok_or("bold list run missing")?;

    let mut reg_doc = dummy_document(vec![list_item("RegularList")], None);
    reg_doc.styles = vec![docsight_core::Style {
        id: "RegularList".to_owned(),
        name: None,
        based_on: None,
        font_family: None,
        font_size_pt: Some(12.0),
        bold: Some(false),
        italic: Some(false),
    }];
    let reg_laid_out = layout_docx(reg_doc)?;
    let reg_list_run = reg_laid_out.pages[0]
        .runs
        .iter()
        .find(|run| run.text == "Wide item text")
        .ok_or("regular list run missing")?;
    assert!(bold_list_run.bbox.width() > reg_list_run.bbox.width());
    Ok(())
}
