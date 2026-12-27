#![no_main]

use docsight_search::execute_spatial_query;
use libfuzzer_sys::fuzz_target;

mod support;

const RELATIONS: [&str; 9] = [
    "above",
    "below",
    "left_of",
    "right_of",
    "inside",
    "near",
    "overlaps",
    "same_row",
    "same_column",
];

const SELECTORS: [&str; 8] = [
    "paragraph",
    "heading",
    "list_item",
    "table",
    "cell",
    "hyperlink",
    "caption",
    "overlay",
];

fuzz_target!(|data: &[u8]| {
    let Some(document) = support::rich_multipage_document() else {
        return;
    };
    let data = support::bounded(data);
    if data.is_empty() {
        return;
    }
    let query = match data[0] % 3 {
        0 => String::from_utf8_lossy(&data[1..]).into_owned(),
        1 => {
            let selector = SELECTORS[usize::from(data[0]) % SELECTORS.len()];
            let relation =
                RELATIONS[usize::from(data.get(1).copied().unwrap_or(0)) % RELATIONS.len()];
            let target =
                SELECTORS[usize::from(data.get(2).copied().unwrap_or(0)) % SELECTORS.len()];
            let needle = String::from_utf8_lossy(data.get(3..).unwrap_or(&[]))
                .replace('"', "")
                .replace('\\', "");
            format!("{selector}[matches(\"{needle}\")] {relation} {target}")
        }
        _ => {
            let left = SELECTORS[usize::from(data[0]) % SELECTORS.len()];
            let right = SELECTORS[usize::from(data.get(1).copied().unwrap_or(0)) % SELECTORS.len()];
            let row = data.get(2).copied().unwrap_or(0) % 5;
            let col = data.get(3).copied().unwrap_or(0) % 5;
            let needle = String::from_utf8_lossy(data.get(4..).unwrap_or(&[]))
                .replace('"', "")
                .replace('\\', "");
            format!("({left} and not {right}[text~=\"{needle}\"]) or cell[row={row},col={col}]")
        }
    };
    let first = execute_spatial_query(document, &query);
    let second = execute_spatial_query(document, &query);
    match (first, second) {
        (Ok(first), Ok(second)) => assert_eq!(first, second),
        (Err(first), Err(second)) => assert_eq!(first.to_string(), second.to_string()),
        results => panic!("non-deterministic spatial query execution: {results:?}"),
    }
});
