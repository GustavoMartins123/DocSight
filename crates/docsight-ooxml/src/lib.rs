mod package;
mod parser;
mod sections;
mod xml_stream;

pub use package::{
    ArchiveStats, DocxArchive, DocxParts, MAX_BINARY_PART_BYTES, MAX_COMPRESSION_RATIO,
    MAX_PACKAGE_ENTRIES, MAX_TOTAL_UNCOMPRESSED_BYTES, MAX_XML_PART_BYTES, MediaPartMetadata,
    MediaPolicy, OpcPartDigest, inspect_opc_parts, read_media_part,
};
pub use parser::{
    MAX_STYLE_DEPTH, MAX_TABLE_DEPTH, parse_docx, parse_docx_from_archive,
    parse_docx_with_media_policy,
};
pub use sections::MAX_SECTION_COLUMNS;
pub use xml_stream::{MAX_XML_DEPTH, MAX_XML_TOKEN_BYTES};
