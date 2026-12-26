mod package;
mod parser;
mod sections;

pub use package::{
    MAX_BINARY_PART_BYTES, MAX_COMPRESSION_RATIO, MAX_PACKAGE_ENTRIES,
    MAX_TOTAL_UNCOMPRESSED_BYTES, MAX_XML_PART_BYTES, OpcPartDigest, inspect_opc_parts,
    read_media_part,
};
pub use parser::{MAX_XML_DEPTH, MAX_XML_NODES, MAX_XML_TOKEN_BYTES, parse_docx};
