use docsight_core::{
    Block, BlockContent, BlockKind, ByteSource, CellFormat, Document, DocumentFormat,
    DocumentMetadata, FigureBlock, FileByteSource, Hyperlink, IrVersion, LayoutFlags, ObjectId,
    Overlay, OverlayKind, Page, ParagraphBlock, ParagraphFormat, Rect, SearchSidecarIndex,
    SearchSidecarReader, SourceSpan, SpatialEntry, SpatialEntryKind, SpatialSidecarIndex,
    SpatialSidecarReader, TableBlock, TableCell, TrackedChanges,
};
use std::io::BufWriter;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn sample_document() -> Result<Document, Box<dyn std::error::Error>> {
    let sha = "a".repeat(64);
    let mut blocks = Vec::new();
    let mut page1_ids = Vec::new();
    let mut page2_ids = Vec::new();

    for idx in 0..48_u32 {
        let page = if idx < 36 { 1 } else { 2 };
        let col = (idx % 6) as f32;
        let row = ((idx % 36) / 6) as f32;
        let x0 = 20.0 + col * 85.0;
        let y0 = 30.0 + row * 90.0;
        let bbox = Rect::new(x0, y0, x0 + 70.0, y0 + 50.0)?;
        let id = ObjectId::new("p", &sha, &format!("block[{idx}]"))?;
        if page == 1 {
            page1_ids.push(id);
        } else {
            page2_ids.push(id);
        }
        blocks.push(Block {
            id,
            kind: BlockKind::Paragraph,
            page: Some(page),
            bbox: Some(bbox),
            z_index: 0,
            reading_order: idx + 1,
            source: SourceSpan::new(format!("page[{page}]/p[{idx}]")),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: ParagraphFormat::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: format!("Invoice Record {idx} Alpha Beta Gamma Caf\u{00e9}"),
                style_id: None,
            }),
        });
    }

    let fig_id = ObjectId::new("fig", &sha, "fig[1]")?;
    page1_ids.push(fig_id);
    blocks.push(Block {
        id: fig_id,
        kind: BlockKind::Figure,
        page: Some(1),
        bbox: Some(Rect::new(40.0, 560.0, 200.0, 680.0)?),
        z_index: 0,
        reading_order: 49,
        source: SourceSpan::new("page[1]/fig[1]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Figure(FigureBlock {
            resource_id: None,
            alt_text: Some("Chart summary".to_owned()),
            caption: Some("Revenue Chart".to_owned()),
            width_pt: Some(160.0),
            height_pt: Some(120.0),
            floating: None,
        }),
    });

    let tbl_id = ObjectId::new("tbl", &sha, "tbl[1]")?;
    let cell_id = ObjectId::new("cell", &sha, "tbl[1]/r0c0")?;
    page2_ids.push(tbl_id);
    blocks.push(Block {
        id: tbl_id,
        kind: BlockKind::Table,
        page: Some(2),
        bbox: Some(Rect::new(50.0, 300.0, 300.0, 420.0)?),
        z_index: 0,
        reading_order: 50,
        source: SourceSpan::new("page[2]/tbl[1]"),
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
                id: cell_id,
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: Some(Rect::new(50.0, 300.0, 300.0, 420.0)?),
                page: Some(2),
                continuations: Vec::new(),
                format: CellFormat::default(),
                text: "Quarterly Margin 42 percent".to_owned(),
                blocks: Vec::new(),
                source: SourceSpan::new("page[2]/tbl[1]/r0c0"),
            }],
            column_widths_pt: Some(vec![250.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }),
    });

    let overlay_id = ObjectId::new("hdr", &sha, "page[1]/hdr[0]")?;
    let link_id = ObjectId::new("lnk", &sha, "link[0]")?;
    Ok(Document {
        version: IrVersion::current(),
        id: format!("doc_{}", &sha[..32]),
        sha256: sha,
        format: DocumentFormat::Pdf,
        size_bytes: 1234,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: Vec::new(),
        pages: vec![
            Page {
                number: 1,
                width_pt: 612.0,
                height_pt: 792.0,
                rotation: 0,
                user_unit: 1.0,
                section_index: None,
                block_ids: page1_ids,
                continued_block_ids: Vec::new(),
                overlays: vec![Overlay {
                    id: overlay_id,
                    kind: OverlayKind::Header,
                    page: 1,
                    bbox: Some(Rect::new(20.0, 5.0, 300.0, 22.0)?),
                    text: "Statement Header".to_owned(),
                    source: SourceSpan::new("page[1]/hdr[0]"),
                    subtype: None,
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: None,
                }],
            },
            Page {
                number: 2,
                width_pt: 612.0,
                height_pt: 792.0,
                rotation: 0,
                user_unit: 1.0,
                section_index: None,
                block_ids: page2_ids,
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            },
        ],
        blocks,
        resources: Vec::new(),
        links: vec![Hyperlink {
            id: link_id,
            text: "Reference Portal".to_owned(),
            target: "https://example.invalid".to_owned(),
            is_external: true,
            page: Some(1),
            bbox: Some(Rect::new(220.0, 580.0, 360.0, 610.0)?),
            anchor_path: None,
            source: SourceSpan::new("page[1]/link[0]"),
        }],
        comments: Vec::new(),
        tracked_changes: TrackedChanges::default(),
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
    })
}

fn brute_distance(left: Rect, right: Rect) -> f64 {
    let dx = if left.x1 < right.x0 {
        f64::from(right.x0 - left.x1)
    } else if right.x1 < left.x0 {
        f64::from(left.x0 - right.x1)
    } else {
        0.0
    };
    let dy = if left.y1 < right.y0 {
        f64::from(right.y0 - left.y1)
    } else if right.y1 < left.y0 {
        f64::from(left.y0 - right.y1)
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn page_entries(document: &Document, page_number: u32) -> Vec<SpatialEntry> {
    let mut entries = Vec::new();
    for (idx, block) in document.blocks.iter().enumerate() {
        for (page, bbox) in block.fragments() {
            if page == page_number {
                entries.push(SpatialEntry {
                    kind: SpatialEntryKind::Block,
                    object_id: block.id,
                    source_index: idx as u32,
                    bbox,
                });
            }
        }
    }
    if let Some(page) = document.pages.iter().find(|p| p.number == page_number) {
        for (idx, overlay) in page.overlays.iter().enumerate() {
            if let Some(bbox) = overlay.bbox {
                entries.push(SpatialEntry {
                    kind: SpatialEntryKind::Overlay,
                    object_id: overlay.id,
                    source_index: idx as u32,
                    bbox,
                });
            }
        }
    }
    for (idx, link) in document.links.iter().enumerate() {
        if link.page == Some(page_number)
            && let Some(bbox) = link.bbox
        {
            entries.push(SpatialEntry {
                kind: SpatialEntryKind::Hyperlink,
                object_id: link.id,
                source_index: idx as u32,
                bbox,
            });
        }
    }
    entries.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.source_index.cmp(&right.source_index))
            .then_with(|| left.object_id.cmp(&right.object_id))
    });
    entries
}

#[test]
fn search_sidecar_round_trips_and_rejects_tampering() -> TestResult {
    let document = sample_document()?;
    let index = SearchSidecarIndex::build(&document)?;
    let bytes = index.to_bytes()?;
    let decoded = SearchSidecarIndex::from_bytes(&bytes)?;
    assert_eq!(index, decoded);
    assert_eq!(bytes, decoded.to_bytes()?);
    decoded.verify_document_sha256(&document.sha256)?;
    assert!(decoded.verify_document_sha256(&"b".repeat(64)).is_err());

    assert_eq!(decoded.candidate_indices_for_literal("ab"), None);
    let cafe = decoded.candidate_indices_for_literal("CAF\u{00c9}");
    assert_eq!(cafe.as_deref().map(<[u32]>::len), Some(48));
    assert_eq!(
        decoded.candidate_indices_for_literal("absent_token_xyz"),
        Some(Vec::new())
    );
    assert_eq!(decoded.query_token("margin").len(), 1);
    assert!(decoded.query_token("missing").is_empty());

    let mut flipped = bytes.clone();
    flipped[bytes.len() - 1] ^= 0x01;
    assert!(SearchSidecarIndex::from_bytes(&flipped).is_err());

    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert!(SearchSidecarIndex::from_bytes(&bad_magic).is_err());

    let mut bad_version = bytes.clone();
    bad_version[7] = 9;
    assert!(SearchSidecarIndex::from_bytes(&bad_version).is_err());

    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(SearchSidecarIndex::from_bytes(&trailing).is_err());

    assert!(SearchSidecarIndex::from_bytes(&bytes[..10]).is_err());
    Ok(())
}

#[test]
fn spatial_rtree_matches_brute_force_and_rejects_tampering() -> TestResult {
    let document = sample_document()?;
    let index = SpatialSidecarIndex::build(&document)?;
    let bytes = index.to_bytes()?;
    let decoded = SpatialSidecarIndex::from_bytes(&bytes)?;
    assert_eq!(index, decoded);
    assert_eq!(bytes, decoded.to_bytes()?);
    decoded.verify_document_sha256(&document.sha256)?;
    assert!(decoded.verify_document_sha256(&"c".repeat(64)).is_err());
    assert_eq!(decoded.page_count(), 2);

    for page in [1_u32, 2_u32] {
        let all = page_entries(&document, page);
        for (px, py) in [
            (25.0, 35.0),
            (20.0, 30.0),
            (90.0, 80.0),
            (250.0, 595.0),
            (100.0, 12.0),
            (600.0, 780.0),
        ] {
            let expected: Vec<SpatialEntry> = all
                .iter()
                .copied()
                .filter(|entry| entry.bbox.contains_point(px, py))
                .collect();
            let actual: Vec<SpatialEntry> = decoded
                .query_point(page, px, py)
                .into_iter()
                .copied()
                .collect();
            assert_eq!(actual, expected, "page {page} point ({px}, {py})");
        }

        for rect in [
            Rect::new(0.0, 0.0, 120.0, 120.0)?,
            Rect::new(90.0, 30.0, 105.0, 80.0)?,
            Rect::new(40.0, 290.0, 360.0, 690.0)?,
            Rect::new(500.0, 700.0, 550.0, 750.0)?,
        ] {
            let expected: Vec<SpatialEntry> = all
                .iter()
                .copied()
                .filter(|entry| entry.bbox.intersects(rect))
                .collect();
            let actual: Vec<SpatialEntry> = decoded
                .query_rect(page, rect)
                .into_iter()
                .copied()
                .collect();
            assert_eq!(actual, expected, "page {page} rect {rect:?}");

            let min_dist = all
                .iter()
                .map(|entry| brute_distance(entry.bbox, rect))
                .min_by(f64::total_cmp);
            let expected_nearest: Vec<SpatialEntry> = match min_dist {
                Some(best) => all
                    .iter()
                    .copied()
                    .filter(|entry| brute_distance(entry.bbox, rect) == best)
                    .collect(),
                None => Vec::new(),
            };
            let actual_nearest: Vec<SpatialEntry> =
                decoded.nearest(page, rect).into_iter().copied().collect();
            assert_eq!(
                actual_nearest, expected_nearest,
                "page {page} nearest {rect:?}"
            );
        }
    }

    assert!(decoded.query_point(99, 10.0, 10.0).is_empty());
    assert!(
        decoded
            .query_rect(99, Rect::new(0.0, 0.0, 10.0, 10.0)?)
            .is_empty()
    );
    assert!(
        decoded
            .nearest(99, Rect::new(0.0, 0.0, 10.0, 10.0)?)
            .is_empty()
    );

    let mut flipped = bytes.clone();
    flipped[bytes.len() - 5] ^= 0x80;
    assert!(SpatialSidecarIndex::from_bytes(&flipped).is_err());

    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'Z';
    assert!(SpatialSidecarIndex::from_bytes(&bad_magic).is_err());
    Ok(())
}

#[test]
fn spatial_rtree_inclusive_handles_zero_area_and_touching_edges() -> TestResult {
    let mut document = sample_document()?;
    let zero_id = ObjectId::new("p", &document.sha256, "zero[0]")?;
    document.blocks.push(Block {
        id: zero_id,
        kind: BlockKind::Paragraph,
        page: Some(2),
        bbox: Some(Rect {
            x0: 100.0,
            y0: 500.0,
            x1: 200.0,
            y1: 500.0,
        }),
        z_index: 0,
        reading_order: 99,
        source: SourceSpan::new("page[2]/zero[0]"),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: ParagraphFormat::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: "Thin rule".to_owned(),
            style_id: None,
        }),
    });
    document.pages[1].block_ids.push(zero_id);

    let index = SpatialSidecarIndex::build(&document)?;
    let touch_rect = Rect {
        x0: 120.0,
        y0: 500.0,
        x1: 180.0,
        y1: 500.0,
    };
    assert!(index.query_rect(2, touch_rect).is_empty());
    let inclusive = index.query_rect_inclusive(2, touch_rect);
    assert!(inclusive.iter().any(|entry| entry.object_id == zero_id));
    Ok(())
}

struct CountingByteSource {
    inner: FileByteSource,
    bytes_read: Arc<AtomicU64>,
}

impl ByteSource for CountingByteSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read_at(offset, buf)?;
        self.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

#[test]
fn windowed_sidecar_readers_match_in_memory_queries_and_detect_tampering() -> TestResult {
    let dir = tempfile::tempdir()?;
    let document = sample_document()?;

    let search = SearchSidecarIndex::build(&document)?;
    let search_path = dir.path().join("doc.search.bin");
    {
        let mut writer = BufWriter::new(std::fs::File::create(&search_path)?);
        search.write_to(&mut writer)?;
        std::io::Write::flush(&mut writer)?;
    }
    let search_bytes_len = std::fs::metadata(&search_path)?.len();
    let search_counter = Arc::new(AtomicU64::new(0));
    let search_source: Arc<dyn ByteSource> = Arc::new(CountingByteSource {
        inner: FileByteSource::open(&search_path)?,
        bytes_read: Arc::clone(&search_counter),
    });
    let search_reader = SearchSidecarReader::open(Arc::clone(&search_source))?;
    search_reader.verify_document_sha256(&document.sha256)?;
    assert!(
        search_reader
            .verify_document_sha256(&"b".repeat(64))
            .is_err()
    );
    assert!(search_reader.entry_count() > 0);
    for idx in 0..search_reader.entry_count() {
        let entry = search_reader.read_entry(idx)?;
        assert!(entry.page_start <= entry.page_end);
    }
    assert!(
        search_reader
            .read_entry(search_reader.entry_count())
            .is_err()
    );
    assert_eq!(
        search_reader.query_token("margin")?,
        search.query_token("margin")
    );
    assert_eq!(
        search_reader.query_token("missing")?,
        search.query_token("missing")
    );
    assert_eq!(
        search_reader.candidate_indices_for_literal("ab")?,
        search.candidate_indices_for_literal("ab")
    );
    assert_eq!(
        search_reader.candidate_indices_for_literal("CAF\u{00e9}")?,
        search.candidate_indices_for_literal("CAF\u{00e9}")
    );
    assert_eq!(
        search_reader.candidate_indices_for_literal("absent_token_xyz")?,
        search.candidate_indices_for_literal("absent_token_xyz")
    );

    let query_counter = Arc::new(AtomicU64::new(0));
    let query_search_source: Arc<dyn ByteSource> = Arc::new(CountingByteSource {
        inner: FileByteSource::open(&search_path)?,
        bytes_read: Arc::clone(&query_counter),
    });
    let query_search_reader = SearchSidecarReader::open(query_search_source)?;
    let _ = query_search_reader.query_token("margin")?;
    assert!(
        query_counter.load(Ordering::Relaxed) < search_bytes_len,
        "windowed token query should read less than the full sidecar file"
    );
    search_reader.verify_checksum()?;
    assert_eq!(search_reader.materialize()?, search);

    let mut search_tampered = std::fs::read(&search_path)?;
    let search_last = search_tampered.len() - 1;
    search_tampered[search_last] ^= 0x01;
    let search_tampered_path = dir.path().join("doc.search.bad.bin");
    std::fs::write(&search_tampered_path, search_tampered)?;
    let bad_search_reader =
        SearchSidecarReader::open(Arc::new(FileByteSource::open(&search_tampered_path)?))?;
    assert!(bad_search_reader.verify_checksum().is_err());

    let spatial = SpatialSidecarIndex::build(&document)?;
    let spatial_path = dir.path().join("doc.spatial.bin");
    {
        let mut writer = BufWriter::new(std::fs::File::create(&spatial_path)?);
        spatial.write_to(&mut writer)?;
        std::io::Write::flush(&mut writer)?;
    }
    let spatial_bytes_len = std::fs::metadata(&spatial_path)?.len();
    let spatial_counter = Arc::new(AtomicU64::new(0));
    let spatial_source: Arc<dyn ByteSource> = Arc::new(CountingByteSource {
        inner: FileByteSource::open(&spatial_path)?,
        bytes_read: Arc::clone(&spatial_counter),
    });
    let spatial_reader = SpatialSidecarReader::open(spatial_source)?;
    spatial_reader.verify_document_sha256(&document.sha256)?;
    assert_eq!(spatial_reader.page_count(), spatial.page_count());
    for page in [1_u32, 2_u32, 99_u32] {
        assert_eq!(spatial_reader.page_bounds(page)?, spatial.page_bounds(page));
        let expected_pt: Vec<SpatialEntry> = spatial
            .query_point(page, 25.0, 35.0)
            .into_iter()
            .copied()
            .collect();
        assert_eq!(spatial_reader.query_point(page, 25.0, 35.0)?, expected_pt);
        let rect = Rect::new(40.0, 290.0, 360.0, 690.0)?;
        let expected_rect: Vec<SpatialEntry> = spatial
            .query_rect(page, rect)
            .into_iter()
            .copied()
            .collect();
        assert_eq!(spatial_reader.query_rect(page, rect)?, expected_rect);
        let expected_inc: Vec<SpatialEntry> = spatial
            .query_rect_inclusive(page, rect)
            .into_iter()
            .copied()
            .collect();
        assert_eq!(
            spatial_reader.query_rect_inclusive(page, rect)?,
            expected_inc
        );
        let expected_near: Vec<SpatialEntry> =
            spatial.nearest(page, rect).into_iter().copied().collect();
        assert_eq!(spatial_reader.nearest(page, rect)?, expected_near);
    }
    let spatial_query_counter = Arc::new(AtomicU64::new(0));
    let spatial_query_reader = SpatialSidecarReader::open(Arc::new(CountingByteSource {
        inner: FileByteSource::open(&spatial_path)?,
        bytes_read: Arc::clone(&spatial_query_counter),
    }))?;
    let _ = spatial_query_reader.query_point(1, 25.0, 35.0)?;
    assert!(
        spatial_query_counter.load(Ordering::Relaxed) < spatial_bytes_len,
        "windowed spatial query should read less than the full sidecar file"
    );
    spatial_reader.verify_checksum()?;
    assert_eq!(spatial_reader.materialize()?, spatial);

    let mut empty_doc = sample_document()?;
    empty_doc.blocks.clear();
    empty_doc.pages.clear();
    empty_doc.links.clear();
    let empty_search = SearchSidecarIndex::build(&empty_doc)?;
    let empty_search_path = dir.path().join("empty.search.bin");
    {
        let mut writer = BufWriter::new(std::fs::File::create(&empty_search_path)?);
        empty_search.write_to(&mut writer)?;
        std::io::Write::flush(&mut writer)?;
    }
    let empty_search_reader =
        SearchSidecarReader::open(Arc::new(FileByteSource::open(&empty_search_path)?))?;
    empty_search_reader.verify_checksum()?;
    assert_eq!(empty_search_reader.materialize()?, empty_search);
    assert!(empty_search_reader.query_token("anything")?.is_empty());

    let empty_spatial = SpatialSidecarIndex::build(&empty_doc)?;
    let empty_spatial_path = dir.path().join("empty.spatial.bin");
    {
        let mut writer = BufWriter::new(std::fs::File::create(&empty_spatial_path)?);
        empty_spatial.write_to(&mut writer)?;
        std::io::Write::flush(&mut writer)?;
    }
    let empty_spatial_reader =
        SpatialSidecarReader::open(Arc::new(FileByteSource::open(&empty_spatial_path)?))?;
    empty_spatial_reader.verify_checksum()?;
    assert_eq!(empty_spatial_reader.materialize()?, empty_spatial);
    assert!(empty_spatial_reader.query_point(1, 10.0, 10.0)?.is_empty());
    Ok(())
}
