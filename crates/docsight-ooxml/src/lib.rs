mod package;
mod parser;
mod sections;
mod theme;
mod xml_stream;

pub use package::{
    ArchiveStats, DocxArchive, MAX_BINARY_PART_BYTES, MAX_COMPRESSION_RATIO, MAX_PACKAGE_ENTRIES,
    MAX_TOTAL_UNCOMPRESSED_BYTES, MAX_XML_PART_BYTES, MediaHandle, MediaPartReader, MediaPolicy,
    OpcPartDigest, inspect_opc_parts, inspect_opc_parts_from_source, inspect_opc_parts_with_budget,
    read_media_part,
};
pub use parser::{
    MAX_STYLE_DEPTH, MAX_TABLE_DEPTH, parse_docx, parse_docx_from_archive, parse_docx_with_budget,
    parse_docx_with_media_policy, parse_docx_with_media_policy_and_budget,
};
pub use xml_stream::{MAX_XML_DEPTH, MAX_XML_TOKEN_BYTES};

#[cfg(test)]
mod tests {
    use docsight_core::{BufWindowReader, ByteSource, FileByteSource};
    use std::io::{Read, Seek, Write};
    use std::sync::Arc;
    use zip::write::SimpleFileOptions;
    use zip::{ZipArchive, ZipWriter};

    #[test]
    fn zip_archive_reads_entries_through_buf_window_reader()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TempGuard(std::path::PathBuf);
        impl Drop for TempGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let path = std::env::temp_dir().join(format!(
            "docsight-bufwindow-zip-{}.docx",
            std::process::id()
        ));
        let guard = TempGuard(path.clone());
        let mut temp = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&guard.0)?;
        {
            let mut writer = ZipWriter::new(&mut temp);
            let options = SimpleFileOptions::default();
            writer.start_file("[Content_Types].xml", options)?;
            writer.write_all(b"<Types/>")?;
            writer.start_file("word/document.xml", options)?;
            writer.write_all(b"<document>hello-stream</document>")?;
            writer.finish()?;
        }
        temp.flush()?;
        temp.rewind()?;

        let source: Arc<dyn ByteSource> =
            Arc::new(FileByteSource::from_file(temp, Some(guard.0.clone()))?);
        let reader = BufWindowReader::with_capacity(source, 64)?;
        let mut archive = ZipArchive::new(reader)?;
        assert_eq!(archive.len(), 2);

        let mut doc_xml = String::new();
        archive
            .by_name("word/document.xml")?
            .read_to_string(&mut doc_xml)?;
        assert_eq!(doc_xml, "<document>hello-stream</document>");
        Ok(())
    }
}
