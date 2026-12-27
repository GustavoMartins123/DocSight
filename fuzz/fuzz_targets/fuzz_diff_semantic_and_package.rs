#![no_main]

use docsight_core::{DocumentSource, ResourceBudget};
use docsight_diff::{
    DiffOptions, diff_documents_with_passwords_and_budget, diff_package, diff_semantic,
};
use docsight_layout::layout_docx;
use docsight_ooxml::parse_docx;
use libfuzzer_sys::fuzz_target;

mod support;

fn split_pair(data: &[u8]) -> (&[u8], &[u8]) {
    if data.len() < 2 {
        return (data, &[]);
    }
    let split = ((usize::from(data[0]) << 8) | usize::from(data[1])) % (data.len() - 1);
    (&data[2..2 + split], &data[2 + split..])
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let budget = ResourceBudget {
        max_document_bytes: Some(2 * 1024 * 1024),
        max_pages: Some(32),
        max_objects: Some(16_384),
        ..ResourceBudget::default()
    };
    match mode % 3 {
        0 => {
            let Some(base) = support::rich_multipage_docx_bytes() else {
                return;
            };
            let (left_mut, right_mut) = split_pair(rest);
            let left_bytes = support::mutate_base(&base, left_mut);
            let right_bytes = support::mutate_base(&base, right_mut);
            let (Ok(left_src), Ok(right_src)) = (
                DocumentSource::from_bytes(left_bytes),
                DocumentSource::from_bytes(right_bytes),
            ) else {
                return;
            };
            let pkg_a = diff_package(&left_src, &right_src);
            let pkg_b = diff_package(&left_src, &right_src);
            match (pkg_a, pkg_b) {
                (Ok(a), Ok(b)) => assert_eq!(a, b),
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                results => panic!("non-deterministic package diff: {results:?}"),
            }
            let opts = DiffOptions::default();
            let full_a = diff_documents_with_passwords_and_budget(
                &left_src, &right_src, &opts, b"", b"", &budget,
            );
            let full_b = diff_documents_with_passwords_and_budget(
                &left_src, &right_src, &opts, b"", b"", &budget,
            );
            match (full_a, full_b) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.package, b.package);
                    assert_eq!(a.semantic.total_changes, b.semantic.total_changes);
                    assert_eq!(a.semantic.lineage_ambiguous, b.semantic.lineage_ambiguous);
                    assert_eq!(a.semantic.records.len(), b.semantic.records.len());
                }
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                results => panic!("non-deterministic document diff: {results:?}"),
            }
        }
        1 => {
            let (left_xml, right_xml) = split_pair(rest);
            let left_doc = support::paragraph_document(left_xml);
            let right_doc = support::paragraph_document(right_xml);
            let (Some(left_pkg), Some(right_pkg)) = (
                support::docx_package(&left_doc, &[]),
                support::docx_package(&right_doc, &[]),
            ) else {
                return;
            };
            let (Ok(left_src), Ok(right_src)) = (
                DocumentSource::from_bytes(left_pkg),
                DocumentSource::from_bytes(right_pkg),
            ) else {
                return;
            };
            let (Ok(left_parsed), Ok(right_parsed)) =
                (parse_docx(&left_src), parse_docx(&right_src))
            else {
                return;
            };
            let (Ok(left_laid), Ok(right_laid)) =
                (layout_docx(left_parsed), layout_docx(right_parsed))
            else {
                return;
            };
            let first = diff_semantic(&left_laid.document, &right_laid.document);
            let second = diff_semantic(&left_laid.document, &right_laid.document);
            match (first, second) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.semantic.total_changes, b.semantic.total_changes);
                    assert_eq!(a.semantic.lineage_ambiguous, b.semantic.lineage_ambiguous);
                    assert_eq!(a.semantic.records, b.semantic.records);
                }
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                (Ok(_), Err(err)) | (Err(err), Ok(_)) => {
                    panic!("non-deterministic semantic diff outcome: {err}")
                }
            }
        }
        _ => {
            let (left_raw, right_raw) = split_pair(rest);
            let (Ok(left_src), Ok(right_src)) = (
                DocumentSource::from_bytes(left_raw.to_vec()),
                DocumentSource::from_bytes(right_raw.to_vec()),
            ) else {
                return;
            };
            let _ = diff_package(&left_src, &right_src);
            let _ = diff_documents_with_passwords_and_budget(
                &left_src,
                &right_src,
                &DiffOptions::default(),
                b"",
                b"",
                &budget,
            );
        }
    }
});
