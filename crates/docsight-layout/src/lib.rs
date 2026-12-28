mod bidi;
pub mod causality;
pub mod doctor;
pub mod font;
mod geometry;
mod headers;
pub mod layout;
mod measure;
mod paginate;
mod tables;

pub use causality::{
    DirectStyleOverrides, DocxLayoutCausality, LineBreakEntry, LineBreakSummary,
    PaginationRulesSnapshot, ResolvedFontMetric, SectionGeometrySnapshot, StyleChainEntry,
    TableSizingCausality, explain_docx_layout,
};
pub use docsight_fonts::{FONT_DIR_ENV, set_font_dir_override};
pub use doctor::{
    FontDoctorFace, FontDoctorReport, FontDoctorRequest, FontDoctorResolution, FontDoctorSource,
    FontDoctorStatus, collect_document_font_requests, default_font_requests, font_doctor_report,
};
pub use font::{
    WrappedLine, char_width, font_fingerprint, text_width, wrap_text, wrap_text_indexed,
};
pub use layout::{
    BorderLayout, FillLayout, ImageLayout, LaidOutDocument, LaidOutPage, LayoutSession,
    MAX_LAYOUT_PAGES, MAX_LAYOUT_STABILIZATION_PASSES, ShapeGeometryKind, ShapeLayout,
    TextRunLayout, layout_docx, layout_docx_with_budget, layout_docx_with_fonts,
    layout_docx_with_fonts_and_budget,
};
pub use paginate::PaginationAction;
pub use tables::{MAX_TABLE_COLUMNS, MAX_TABLE_ROWS};
