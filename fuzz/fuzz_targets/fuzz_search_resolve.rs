#![no_main]

use docsight_search::{PageRange, SemanticKind, resolve};
use libfuzzer_sys::fuzz_target;

mod support;

const ALL_KINDS: [Option<SemanticKind>; 16] = [
    None,
    Some(SemanticKind::Paragraph),
    Some(SemanticKind::Heading),
    Some(SemanticKind::ListItem),
    Some(SemanticKind::Table),
    Some(SemanticKind::Figure),
    Some(SemanticKind::Shape),
    Some(SemanticKind::Note),
    Some(SemanticKind::Unknown),
    Some(SemanticKind::Header),
    Some(SemanticKind::Footer),
    Some(SemanticKind::Watermark),
    Some(SemanticKind::CommentMarker),
    Some(SemanticKind::Annotation),
    Some(SemanticKind::TableCell),
    Some(SemanticKind::Hyperlink),
];

fuzz_target!(|data: &[u8]| {
    let Some(document) = support::rich_multipage_document() else {
        return;
    };
    let data = support::bounded(data);
    if data.len() < 2 {
        return;
    }
    let kind = ALL_KINDS[usize::from(data[0]) % ALL_KINDS.len()];
    let pages = match data[1] % 5 {
        0 => None,
        1 => Some(PageRange { start: 1, end: 1 }),
        2 => Some(PageRange { start: 2, end: 3 }),
        3 => Some(PageRange { start: 1, end: 3 }),
        _ => Some(PageRange {
            start: u32::from(data[1] % 4),
            end: u32::from((data[1] >> 2) % 4),
        }),
    };
    let query = String::from_utf8_lossy(&data[2..]);
    let first = resolve(document, &query, kind, pages);
    let second = resolve(document, &query, kind, pages);
    match (first, second) {
        (Ok(a), Ok(b)) => assert_eq!(a, b),
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
        results => panic!("non-deterministic resolve execution: {results:?}"),
    }
});
