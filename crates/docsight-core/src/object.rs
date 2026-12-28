use crate::{
    Block, BlockContent, BlockKind, DocsightError, Document, Hyperlink, ObjectId, Overlay,
    OverlayKind, Rect, SourceSpan, TableCell,
};
use serde::{Deserialize, Serialize};

const MAX_OBJECT_NESTING: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentObjectKind {
    Block,
    TableCell,
    Overlay,
    Hyperlink,
}

#[derive(Clone, Copy, Debug)]
pub enum DocumentObject<'a> {
    Block {
        block: &'a Block,
        container: Option<&'a Block>,
    },
    TableCell {
        table: &'a Block,
        cell: &'a TableCell,
    },
    Overlay(&'a Overlay),
    Hyperlink(&'a Hyperlink),
}

impl<'a> DocumentObject<'a> {
    pub fn kind(&self) -> DocumentObjectKind {
        match self {
            Self::Block { .. } => DocumentObjectKind::Block,
            Self::TableCell { .. } => DocumentObjectKind::TableCell,
            Self::Overlay(_) => DocumentObjectKind::Overlay,
            Self::Hyperlink(_) => DocumentObjectKind::Hyperlink,
        }
    }

    pub fn id(&self) -> &'a ObjectId {
        match self {
            Self::Block { block, .. } => &block.id,
            Self::TableCell { cell, .. } => &cell.id,
            Self::Overlay(overlay) => &overlay.id,
            Self::Hyperlink(link) => &link.id,
        }
    }

    pub fn block_kind(&self) -> Option<BlockKind> {
        match self {
            Self::Block { block, .. } => Some(block.kind),
            _ => None,
        }
    }

    pub fn overlay_kind(&self) -> Option<OverlayKind> {
        match self {
            Self::Overlay(overlay) => Some(overlay.kind),
            _ => None,
        }
    }

    pub fn container(&self) -> Option<&'a Block> {
        match self {
            Self::Block { container, .. } => *container,
            Self::TableCell { table, .. } => Some(table),
            Self::Overlay(_) | Self::Hyperlink(_) => None,
        }
    }

    pub fn page(&self) -> Option<u32> {
        match self {
            Self::Block { block, container } => block
                .page
                .or_else(|| container.and_then(|container| container.page)),
            Self::TableCell { table, cell } => cell.page.or(table.page),
            Self::Overlay(overlay) => Some(overlay.page),
            Self::Hyperlink(link) => link.page,
        }
    }

    pub fn bbox(&self) -> Option<Rect> {
        match self {
            Self::Block { block, .. } => block.bbox,
            Self::TableCell { cell, .. } => cell.bbox,
            Self::Overlay(overlay) => overlay.bbox,
            Self::Hyperlink(link) => link.bbox,
        }
    }

    pub fn fragments(&self) -> Vec<(u32, Rect)> {
        match self {
            Self::TableCell { cell, .. } => self
                .page()
                .zip(cell.bbox)
                .into_iter()
                .chain(
                    cell.continuations
                        .iter()
                        .map(|fragment| (fragment.page, fragment.bbox)),
                )
                .collect(),
            Self::Block { block, .. } => block.fragments().collect(),
            _ => self.page().zip(self.bbox()).into_iter().collect(),
        }
    }

    pub fn continuations(&self) -> &'a [crate::BlockContinuation] {
        match self {
            Self::TableCell { cell, .. } => &cell.continuations,
            Self::Block { block, .. } => &block.continuations,
            _ => &[],
        }
    }

    pub fn occupies_page(&self, page: u32) -> bool {
        match self {
            Self::TableCell { cell, .. } => {
                self.page() == Some(page)
                    || cell
                        .continuations
                        .iter()
                        .any(|fragment| fragment.page == page)
            }
            Self::Block { block, .. } => block.occupies_page(page),
            _ => self.page() == Some(page),
        }
    }

    pub fn bbox_on_page(&self, page: u32) -> Option<Rect> {
        match self {
            Self::TableCell { cell, .. } => {
                if self.page() == Some(page) {
                    cell.bbox
                } else {
                    cell.continuations
                        .iter()
                        .find(|fragment| fragment.page == page)
                        .map(|fragment| fragment.bbox)
                }
            }
            Self::Block { block, .. } => block.bbox_on_page(page),
            _ => self.bbox().filter(|_| self.page() == Some(page)),
        }
    }

    pub fn location_at_char(&self, char_index: usize) -> (Option<u32>, Option<Rect>) {
        match self {
            Self::Block { block, .. } if !block.continuations.is_empty() => {
                match block.fragment_at_char(char_index) {
                    Some((page, bbox)) => (Some(page), Some(bbox)),
                    None => (self.page(), self.bbox()),
                }
            }
            _ => (self.page(), self.bbox()),
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Block { block, .. } => block.text(),
            Self::TableCell { cell, .. } => cell.text.clone(),
            Self::Overlay(overlay) => overlay.text.clone(),
            Self::Hyperlink(link) => link.text.clone(),
        }
    }

    pub fn source(&self) -> &'a SourceSpan {
        match self {
            Self::Block { block, .. } => &block.source,
            Self::TableCell { cell, .. } => &cell.source,
            Self::Overlay(overlay) => &overlay.source,
            Self::Hyperlink(link) => &link.source,
        }
    }

    pub fn confidence(&self) -> f32 {
        match self {
            Self::Block { block, .. } => block.confidence,
            Self::TableCell { table, .. } => table.confidence,
            Self::Overlay(_) | Self::Hyperlink(_) => 1.0,
        }
    }

    pub fn reading_order(&self) -> Option<u32> {
        match self {
            Self::Block { block, container } => Some(
                container
                    .map(|container| container.reading_order)
                    .unwrap_or(block.reading_order),
            ),
            Self::TableCell { table, .. } => Some(table.reading_order),
            Self::Overlay(_) | Self::Hyperlink(_) => None,
        }
    }

    pub fn anchor_block(&self) -> Option<&'a Block> {
        match self {
            Self::Block { block, container } => Some(container.unwrap_or(block)),
            Self::TableCell { table, .. } => Some(table),
            Self::Overlay(_) | Self::Hyperlink(_) => None,
        }
    }
}

impl Document {
    pub fn resolve_object(&self, id: &str) -> Result<Option<DocumentObject<'_>>, DocsightError> {
        for block in &self.blocks {
            if let Some(found) = find_in_block(block, None, id, 0)? {
                return Ok(Some(found));
            }
        }
        for page in &self.pages {
            if let Some(overlay) = page
                .overlays
                .iter()
                .find(|overlay| overlay.id.as_str() == id)
            {
                return Ok(Some(DocumentObject::Overlay(overlay)));
            }
        }
        Ok(self
            .links
            .iter()
            .find(|link| link.id.as_str() == id)
            .map(DocumentObject::Hyperlink))
    }

    pub fn object_ids(&self) -> Result<Vec<&ObjectId>, DocsightError> {
        let mut ids = Vec::new();
        for block in &self.blocks {
            collect_block_ids(block, &mut ids, 0)?;
        }
        for page in &self.pages {
            ids.extend(page.overlays.iter().map(|overlay| &overlay.id));
        }
        ids.extend(self.links.iter().map(|link| &link.id));
        Ok(ids)
    }
}

fn find_in_block<'a>(
    block: &'a Block,
    top_level: Option<&'a Block>,
    id: &str,
    depth: usize,
) -> Result<Option<DocumentObject<'a>>, DocsightError> {
    if depth > MAX_OBJECT_NESTING {
        return Err(DocsightError::ResourceLimit {
            resource: "nested object depth".to_owned(),
            limit: MAX_OBJECT_NESTING as u64,
        });
    }
    if block.id.as_str() == id {
        return Ok(Some(DocumentObject::Block {
            block,
            container: top_level,
        }));
    }
    let anchor = top_level.unwrap_or(block);
    match &block.content {
        BlockContent::Table(table) => {
            for cell in &table.cells {
                if cell.id.as_str() == id {
                    return Ok(Some(DocumentObject::TableCell {
                        table: anchor,
                        cell,
                    }));
                }
                for nested in &cell.blocks {
                    if let Some(found) = find_in_block(nested, Some(anchor), id, depth + 1)? {
                        return Ok(Some(found));
                    }
                }
            }
        }
        BlockContent::Shape(shape) => {
            for nested in &shape.blocks {
                if let Some(found) = find_in_block(nested, Some(anchor), id, depth + 1)? {
                    return Ok(Some(found));
                }
            }
        }
        _ => {}
    }
    Ok(None)
}

fn collect_block_ids<'a>(
    block: &'a Block,
    ids: &mut Vec<&'a ObjectId>,
    depth: usize,
) -> Result<(), DocsightError> {
    if depth > MAX_OBJECT_NESTING {
        return Err(DocsightError::ResourceLimit {
            resource: "nested object depth".to_owned(),
            limit: MAX_OBJECT_NESTING as u64,
        });
    }
    ids.push(&block.id);
    match &block.content {
        BlockContent::Table(table) => {
            for cell in &table.cells {
                ids.push(&cell.id);
                for nested in &cell.blocks {
                    collect_block_ids(nested, ids, depth + 1)?;
                }
            }
        }
        BlockContent::Shape(shape) => {
            for nested in &shape.blocks {
                collect_block_ids(nested, ids, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DocumentFormat, IrVersion, TableBlock, TrackedChanges};

    fn nested_table_document(levels: usize) -> Result<Document, DocsightError> {
        let mut current = Block {
            id: ObjectId::from_raw("p_leaf")?,
            kind: BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new("leaf"),
            confidence: 1.0,
            flags: crate::LayoutFlags::default(),
            format: crate::ParagraphFormat::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(crate::ParagraphBlock {
                text: "deep value".to_owned(),
                style_id: None,
            }),
        };
        for level in 0..levels {
            let cell = TableCell {
                id: ObjectId::from_raw(format!("cell_{level}"))?,
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: crate::CellFormat::default(),
                text: "deep value".to_owned(),
                blocks: vec![current],
                source: SourceSpan::new(format!("cell_{level}")),
            };
            current = Block {
                id: ObjectId::from_raw(format!("tbl_{level}"))?,
                kind: BlockKind::Table,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: 1,
                source: SourceSpan::new(format!("tbl_{level}")),
                confidence: 1.0,
                flags: crate::LayoutFlags::default(),
                format: crate::ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(TableBlock {
                    rows: 1,
                    columns: 1,
                    header_rows: 0,
                    cells: vec![cell],
                    column_widths_pt: None,
                    row_heights_pt: Vec::new(),
                    cant_split_rows: Vec::new(),
                    detector: None,
                }),
            };
        }
        Ok(Document {
            version: IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 0,
            metadata: crate::DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: Vec::new(),
            blocks: vec![current],
            resources: Vec::new(),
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
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        })
    }

    #[test]
    fn object_traversal_rejects_nesting_beyond_limit() -> Result<(), DocsightError> {
        let within_limit = nested_table_document(MAX_OBJECT_NESTING)?;
        assert!(matches!(within_limit.resolve_object("p_leaf"), Ok(Some(_))));
        assert!(within_limit.object_ids().is_ok());

        let too_deep = nested_table_document(MAX_OBJECT_NESTING + 1)?;
        assert!(matches!(
            too_deep.resolve_object("p_leaf"),
            Err(DocsightError::ResourceLimit { limit: 64, .. })
        ));
        assert!(matches!(
            too_deep.object_ids(),
            Err(DocsightError::ResourceLimit { limit: 64, .. })
        ));
        Ok(())
    }
}
