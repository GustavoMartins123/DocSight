use docsight_core::{DocumentSource, Rect, SpatialSidecarIndex};
use docsight_ingest::ingest;
use docsight_render::{HitQuery, hit_test, hit_test_with_index};
use std::path::PathBuf;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation")
        .join(name)
}

#[test]
fn hit_test_with_spatial_sidecar_matches_brute_force() -> TestResult {
    for name in ["sample_semantic.pdf", "sample_table_ruled.pdf"] {
        let source = DocumentSource::open(fixture(name))?;
        let document = ingest(&source)?;
        let raw = SpatialSidecarIndex::build(&document)?.to_bytes()?;
        let index = SpatialSidecarIndex::from_bytes(&raw)?;

        for page in &document.pages {
            for (x, y) in [
                (10.0, 10.0),
                (72.0, 72.0),
                (120.0, 140.0),
                (200.0, 260.0),
                (300.0, 400.0),
                (page.width_pt * 0.5, page.height_pt * 0.5),
            ] {
                let query = HitQuery::Point(x, y);
                let expected = hit_test(&document, page.number, &query)?;
                let actual = hit_test_with_index(&document, page.number, &query, &index)?;
                assert_eq!(
                    actual, expected,
                    "{name} page {} point ({x},{y})",
                    page.number
                );
            }
            for rect in [
                Rect::new(0.0, 0.0, 200.0, 200.0)?,
                Rect::new(50.0, 100.0, 450.0, 500.0)?,
                Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?,
                Rect::new(580.0, 760.0, 610.0, 790.0)?,
            ] {
                let query = HitQuery::BBox(rect);
                let expected = hit_test(&document, page.number, &query)?;
                let actual = hit_test_with_index(&document, page.number, &query, &index)?;
                assert_eq!(
                    actual, expected,
                    "{name} page {} rect {rect:?}",
                    page.number
                );
            }
        }
    }
    Ok(())
}

#[test]
fn hit_test_with_mismatched_spatial_sidecar_fails_closed() -> TestResult {
    let first = ingest(&DocumentSource::open(fixture("sample_semantic.pdf"))?)?;
    let second = ingest(&DocumentSource::open(fixture("sample_table_ruled.pdf"))?)?;
    let wrong_index = SpatialSidecarIndex::build(&second)?;
    assert!(hit_test_with_index(&first, 1, &HitQuery::Point(72.0, 72.0), &wrong_index).is_err());
    Ok(())
}
