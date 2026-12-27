mod bidi;
pub mod font;
mod geometry;
mod headers;
pub mod layout;
mod measure;
mod paginate;
mod tables;

pub use docsight_fonts::{FONT_DIR_ENV, set_font_dir_override};
pub use font::{
    WrappedLine, char_width, font_fingerprint, text_width, wrap_text, wrap_text_indexed,
};
pub use layout::{
    BorderLayout, LaidOutDocument, LaidOutPage, LayoutSession, MAX_LAYOUT_PAGES,
    MAX_LAYOUT_STABILIZATION_PASSES, TextRunLayout, layout_docx, layout_docx_with_budget,
    layout_docx_with_fonts, layout_docx_with_fonts_and_budget,
};
pub use tables::{MAX_TABLE_COLUMNS, MAX_TABLE_ROWS};
