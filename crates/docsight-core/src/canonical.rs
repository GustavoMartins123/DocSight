use crate::hash::{FxHashMap, FxHashSet};
use crate::{Block, BlockContent, DocsightError, Document, ObjectId};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum CanonicalViolation {
    DuplicateObjectId {
        id: ObjectId,
    },
    PageOutOfOrder {
        previous: u32,
        current: u32,
    },
    BlockOutOfOrder {
        previous: ObjectId,
        current: ObjectId,
    },
    PageIndexUnknownBlock {
        page: u32,
        id: ObjectId,
    },
    PageIndexForeignBlock {
        page: u32,
        id: ObjectId,
        block_page: Option<u32>,
    },
    PageIndexMissingBlock {
        page: u32,
        id: ObjectId,
    },
    PageIndexOutOfOrder {
        page: u32,
        previous: ObjectId,
        current: ObjectId,
    },
    OverlayPageUnknown {
        page: u32,
        id: ObjectId,
    },
    ContinuationWithoutPlacement {
        id: ObjectId,
    },
    ContinuationOutOfOrder {
        id: ObjectId,
        page: u32,
    },
    ContinuationIndexUnknownBlock {
        page: u32,
        id: ObjectId,
    },
    ContinuationIndexForeignBlock {
        page: u32,
        id: ObjectId,
    },
    ContinuationIndexMissingBlock {
        page: u32,
        id: ObjectId,
    },
    ContinuationIndexOutOfOrder {
        page: u32,
        previous: ObjectId,
        current: ObjectId,
    },
    PageSectionUnknown {
        page: u32,
        section_index: u32,
    },
}

impl Display for CanonicalViolation {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateObjectId { id } => {
                write!(
                    formatter,
                    "object id {id} is assigned to more than one object"
                )
            }
            Self::PageOutOfOrder { previous, current } => write!(
                formatter,
                "page {current} follows page {previous} instead of ascending page order"
            ),
            Self::BlockOutOfOrder { previous, current } => write!(
                formatter,
                "block {current} follows block {previous} instead of ascending page and reading order"
            ),
            Self::PageIndexUnknownBlock { page, id } => write!(
                formatter,
                "page {page} indexes block {id} which does not exist"
            ),
            Self::PageIndexForeignBlock {
                page,
                id,
                block_page,
            } => match block_page {
                Some(block_page) => write!(
                    formatter,
                    "page {page} indexes block {id} which is placed on page {block_page}"
                ),
                None => write!(
                    formatter,
                    "page {page} indexes block {id} which has no page placement"
                ),
            },
            Self::PageIndexMissingBlock { page, id } => write!(
                formatter,
                "block {id} is placed on page {page} but is missing from the page index"
            ),
            Self::PageIndexOutOfOrder {
                page,
                previous,
                current,
            } => write!(
                formatter,
                "page {page} indexes block {current} after block {previous} instead of reading order"
            ),
            Self::OverlayPageUnknown { page, id } => write!(
                formatter,
                "overlay {id} references page {page} which the document does not declare"
            ),
            Self::ContinuationWithoutPlacement { id } => write!(
                formatter,
                "block {id} declares continuations without a primary page and bounding box"
            ),
            Self::ContinuationOutOfOrder { id, page } => write!(
                formatter,
                "block {id} continues on page {page} out of ascending page or text order"
            ),
            Self::ContinuationIndexUnknownBlock { page, id } => write!(
                formatter,
                "page {page} lists continued block {id} which does not exist"
            ),
            Self::ContinuationIndexForeignBlock { page, id } => write!(
                formatter,
                "page {page} lists continued block {id} which does not continue on that page"
            ),
            Self::ContinuationIndexMissingBlock { page, id } => write!(
                formatter,
                "block {id} continues on page {page} but is missing from its continued block index"
            ),
            Self::ContinuationIndexOutOfOrder {
                page,
                previous,
                current,
            } => write!(
                formatter,
                "page {page} lists continued block {current} after {previous} instead of reading order"
            ),
            Self::PageSectionUnknown {
                page,
                section_index,
            } => write!(
                formatter,
                "page {page} references section {section_index} which the document does not declare"
            ),
        }
    }
}

pub fn canonical_violations(document: &Document) -> Vec<CanonicalViolation> {
    let mut seen_ids: FxHashSet<ObjectId> = FxHashSet::default();
    let mut duplicates: FxHashSet<ObjectId> = FxHashSet::default();
    let mut page_numbers: FxHashSet<u32> = FxHashSet::default();
    let mut page_order_violations = Vec::new();
    let mut previous_page: Option<u32> = None;
    for page in &document.pages {
        if let Some(previous_number) = previous_page
            && page.number <= previous_number
        {
            page_order_violations.push(CanonicalViolation::PageOutOfOrder {
                previous: previous_number,
                current: page.number,
            });
        }
        previous_page = Some(page.number);
        page_numbers.insert(page.number);
        for overlay in &page.overlays {
            record_id(overlay.id, &mut seen_ids, &mut duplicates);
        }
    }

    let mut blocks_by_id: FxHashMap<ObjectId, &Block> = FxHashMap::default();
    let mut blocks_by_page: FxHashMap<u32, Vec<&Block>> = FxHashMap::default();
    let mut expected_continuations: FxHashMap<u32, Vec<ObjectId>> = FxHashMap::default();
    let mut block_order_violations = Vec::new();
    let mut continuation_violations = Vec::new();
    let mut previous_block: Option<&Block> = None;
    for block in &document.blocks {
        if let Some(prev) = previous_block
            && block_sort_key(block) <= block_sort_key(prev)
        {
            block_order_violations.push(CanonicalViolation::BlockOutOfOrder {
                previous: prev.id,
                current: block.id,
            });
        }
        previous_block = Some(block);
        blocks_by_id.insert(block.id, block);
        if let Some(page) = block.page {
            blocks_by_page.entry(page).or_default().push(block);
        }
        for continuation in &block.continuations {
            expected_continuations
                .entry(continuation.page)
                .or_default()
                .push(block.id);
        }
        scan_block(
            block,
            &page_numbers,
            &mut seen_ids,
            &mut duplicates,
            &mut continuation_violations,
        );
    }

    for link in &document.links {
        record_id(link.id, &mut seen_ids, &mut duplicates);
    }
    for comment in &document.comments {
        record_id(comment.id, &mut seen_ids, &mut duplicates);
    }
    let mut section_indexes: FxHashSet<u32> = FxHashSet::default();
    for section in &document.sections {
        record_id(section.id, &mut seen_ids, &mut duplicates);
        section_indexes.insert(section.section_index);
    }
    for resource in &document.resources {
        record_id(resource.id, &mut seen_ids, &mut duplicates);
    }

    let mut page_index_violations = Vec::new();
    let mut overlay_violations = Vec::new();
    let mut continuation_index_violations = Vec::new();
    let mut continuation_missing_violations = Vec::new();
    let mut section_violations = Vec::new();
    for page in &document.pages {
        let mut indexed: FxHashSet<ObjectId> = FxHashSet::default();
        let mut previous: Option<&Block> = None;
        for &id in &page.block_ids {
            indexed.insert(id);
            let Some(block) = blocks_by_id.get(&id) else {
                page_index_violations.push(CanonicalViolation::PageIndexUnknownBlock {
                    page: page.number,
                    id,
                });
                continue;
            };
            if block.page != Some(page.number) {
                page_index_violations.push(CanonicalViolation::PageIndexForeignBlock {
                    page: page.number,
                    id,
                    block_page: block.page,
                });
            }
            if let Some(prev) = previous
                && block.reading_order <= prev.reading_order
            {
                page_index_violations.push(CanonicalViolation::PageIndexOutOfOrder {
                    page: page.number,
                    previous: prev.id,
                    current: block.id,
                });
            }
            previous = Some(block);
        }
        for block in blocks_by_page.get(&page.number).into_iter().flatten() {
            if !indexed.contains(&block.id) {
                page_index_violations.push(CanonicalViolation::PageIndexMissingBlock {
                    page: page.number,
                    id: block.id,
                });
            }
        }

        for overlay in &page.overlays {
            if !page_numbers.contains(&overlay.page) {
                overlay_violations.push(CanonicalViolation::OverlayPageUnknown {
                    page: overlay.page,
                    id: overlay.id,
                });
            }
        }

        let mut indexed_continuations: FxHashSet<ObjectId> = FxHashSet::default();
        let mut previous_continued: Option<&Block> = None;
        for &id in &page.continued_block_ids {
            indexed_continuations.insert(id);
            let Some(block) = blocks_by_id.get(&id) else {
                continuation_index_violations.push(
                    CanonicalViolation::ContinuationIndexUnknownBlock {
                        page: page.number,
                        id,
                    },
                );
                continue;
            };
            if !block
                .continuations
                .iter()
                .any(|continuation| continuation.page == page.number)
            {
                continuation_index_violations.push(
                    CanonicalViolation::ContinuationIndexForeignBlock {
                        page: page.number,
                        id,
                    },
                );
            }
            if let Some(prev) = previous_continued
                && block.reading_order <= prev.reading_order
            {
                continuation_index_violations.push(
                    CanonicalViolation::ContinuationIndexOutOfOrder {
                        page: page.number,
                        previous: prev.id,
                        current: block.id,
                    },
                );
            }
            previous_continued = Some(block);
        }
        for id in expected_continuations
            .get(&page.number)
            .into_iter()
            .flatten()
        {
            if !indexed_continuations.contains(id) {
                continuation_missing_violations.push(
                    CanonicalViolation::ContinuationIndexMissingBlock {
                        page: page.number,
                        id: *id,
                    },
                );
            }
        }

        if let Some(section_index) = page.section_index
            && !section_indexes.contains(&section_index)
        {
            section_violations.push(CanonicalViolation::PageSectionUnknown {
                page: page.number,
                section_index,
            });
        }
    }

    let mut duplicate_list: Vec<ObjectId> = duplicates.into_iter().collect();
    duplicate_list.sort_unstable();
    let mut violations = Vec::with_capacity(
        duplicate_list.len()
            + page_order_violations.len()
            + block_order_violations.len()
            + page_index_violations.len()
            + overlay_violations.len()
            + continuation_violations.len()
            + continuation_index_violations.len()
            + continuation_missing_violations.len()
            + section_violations.len(),
    );
    violations.extend(
        duplicate_list
            .into_iter()
            .map(|id| CanonicalViolation::DuplicateObjectId { id }),
    );
    violations.extend(page_order_violations);
    violations.extend(block_order_violations);
    violations.extend(page_index_violations);
    violations.extend(overlay_violations);
    violations.extend(continuation_violations);
    violations.extend(continuation_index_violations);
    violations.extend(continuation_missing_violations);
    violations.extend(section_violations);
    violations
}

pub fn validate_canonical(document: &Document) -> Result<(), DocsightError> {
    let violations = canonical_violations(document);
    if violations.is_empty() {
        return Ok(());
    }
    let message = violations
        .iter()
        .map(CanonicalViolation::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    Err(DocsightError::BackendFailure {
        backend: "document-ir".to_owned(),
        message: format!("canonical ordering contract violated: {message}"),
    })
}

fn record_id(id: ObjectId, seen: &mut FxHashSet<ObjectId>, duplicates: &mut FxHashSet<ObjectId>) {
    if !seen.insert(id) {
        duplicates.insert(id);
    }
}

fn block_sort_key(block: &Block) -> (u32, u32) {
    (block.page.unwrap_or(0), block.reading_order)
}

fn scan_block(
    block: &Block,
    pages: &FxHashSet<u32>,
    seen_ids: &mut FxHashSet<ObjectId>,
    duplicates: &mut FxHashSet<ObjectId>,
    violations: &mut Vec<CanonicalViolation>,
) {
    record_id(block.id, seen_ids, duplicates);
    collect_fragment_violations(
        block.id,
        (block.page, block.bbox),
        &block.continuations,
        (
            block.text_len_chars(),
            matches!(block.content, BlockContent::Table(_)),
        ),
        pages,
        violations,
    );
    match &block.content {
        BlockContent::Table(table) => {
            for cell in &table.cells {
                record_id(cell.id, seen_ids, duplicates);
                collect_fragment_violations(
                    cell.id,
                    (cell.page, cell.bbox),
                    &cell.continuations,
                    (cell.text.chars().count(), true),
                    pages,
                    violations,
                );
                for child in &cell.blocks {
                    scan_block(child, pages, seen_ids, duplicates, violations);
                }
            }
        }
        BlockContent::Shape(shape) => {
            for child in &shape.blocks {
                scan_block(child, pages, seen_ids, duplicates, violations);
            }
        }
        _ => {}
    }
}

fn collect_fragment_violations(
    id: ObjectId,
    placement: (Option<u32>, Option<crate::Rect>),
    continuations: &[crate::BlockContinuation],
    text: (usize, bool),
    pages: &FxHashSet<u32>,
    violations: &mut Vec<CanonicalViolation>,
) {
    if continuations.is_empty() {
        return;
    }
    let Some(primary) = placement.0.filter(|_| placement.1.is_some()) else {
        violations.push(CanonicalViolation::ContinuationWithoutPlacement { id });
        return;
    };
    let mut previous_page = primary;
    let mut previous_char = 0;
    for continuation in continuations {
        let invalid_offset = if text.1 {
            continuation.text_start_char < previous_char
        } else {
            continuation.text_start_char <= previous_char
        };
        if continuation.page <= previous_page
            || invalid_offset
            || continuation.text_start_char > text.0
            || !pages.contains(&continuation.page)
        {
            violations.push(CanonicalViolation::ContinuationOutOfOrder {
                id,
                page: continuation.page,
            });
        }
        previous_page = continuation.page;
        previous_char = continuation.text_start_char;
    }
}
