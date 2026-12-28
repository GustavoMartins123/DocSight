mod classes;
mod compare;
mod engine;
mod graded;
mod ground_truth;
mod measure;

pub use classes::{
    COMPLEXITIES, DocumentClass, SIGNAL_METRICS, Signal, Taxonomy, load_taxonomy, read_taxonomy,
    validate_taxonomy,
};
pub use compare::{COMPARISON_SCHEMA, Candidate, Change, Comparison, compare};
pub use engine::{
    CoverageSummary, DiffSummary, EngineSession, Geometry, Observation, RENDER_DPI, RENDER_PAGE,
    RenderSummary, Structure, TablesSummary, TextSummary, render_covers_page, signal_values,
};
pub use graded::{
    GradedAssessment, GradedThresholds, MultiPageObservation, PageGradedOutcome, PageObservation,
    RenderPixelComparison, TextSimilarity, aggregate_graded_assessment, compare_rendered_png,
    compare_text_similarity, grade_multi_page, grade_page_pair, validate_graded_thresholds,
};
pub use ground_truth::{
    DiffExpectation, GROUND_TRUTH_SCHEMA, GroundTruth, Proposal, REVIEW_STATUSES, Review,
    load_register, prepare_with, validate_record,
};
pub use measure::{
    BASES, ClassSummary, DocumentResult, EXTRAPOLATION, METRICS, MeasureInputs, MetricOutcome,
    QUALITY_REPORT_SCHEMA, QualityReport, STATUSES, Tally, measure_with, validate_report,
};
