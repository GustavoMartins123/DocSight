#![no_main]

use docsight_search::{
    FindMode, FindObjectKind, FindRequest, find_summary_with_limit, find_with_limit,
};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeSet;

mod support;

const ALL_KINDS: [FindObjectKind; 15] = [
    FindObjectKind::Paragraph,
    FindObjectKind::Heading,
    FindObjectKind::ListItem,
    FindObjectKind::Table,
    FindObjectKind::Figure,
    FindObjectKind::Shape,
    FindObjectKind::Note,
    FindObjectKind::Unknown,
    FindObjectKind::TableCell,
    FindObjectKind::Header,
    FindObjectKind::Footer,
    FindObjectKind::Watermark,
    FindObjectKind::CommentMarker,
    FindObjectKind::Annotation,
    FindObjectKind::Hyperlink,
];

fuzz_target!(|data: &[u8]| {
    let Some(document) = support::rich_multipage_document() else {
        return;
    };
    let data = support::bounded(data);
    if data.len() < 4 {
        return;
    }
    let flags = data[0];
    let kind_mask = u16::from_le_bytes([data[1], data[2]]);
    let mode = if flags & 1 == 0 {
        FindMode::Literal
    } else {
        FindMode::Regex
    };
    let ignore_case = flags & 2 != 0;
    let pages = match flags & 0x0c {
        0 => None,
        4 => Some((1, 1)),
        8 => Some((2, 3)),
        _ => Some((u32::from(data[3] % 4), u32::from((data[3] >> 2) % 4))),
    };
    let mut kinds = BTreeSet::new();
    for (index, kind) in ALL_KINDS.iter().copied().enumerate() {
        if (kind_mask & (1_u16 << index)) != 0 {
            kinds.insert(kind);
        }
    }
    let pattern = String::from_utf8_lossy(&data[4..]).into_owned();
    let request = FindRequest {
        pattern,
        mode,
        ignore_case,
        kinds,
        pages,
        region: None,
    };
    let match_limit = Some(256_usize);
    let first = find_with_limit(document, &request, match_limit);
    let second = find_with_limit(document, &request, match_limit);
    let summary = find_summary_with_limit(document, &request, match_limit);
    match (first, second, summary) {
        (Ok(a), Ok(b), Ok(s)) => {
            assert_eq!(a.total_matches, b.total_matches);
            assert_eq!(a.matches, b.matches);
            assert_eq!(a.total_matches, s.total_matches);
        }
        (Err(a), Err(b), Err(s)) => {
            assert_eq!(a.to_string(), b.to_string());
            assert_eq!(a.to_string(), s.to_string());
        }
        results => panic!("non-deterministic find execution: {results:?}"),
    }
});
