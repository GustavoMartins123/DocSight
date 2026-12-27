#![no_main]

use docsight_core::{CellFormat, ObjectId, SourceSpan, TableBlock, TableCell};
use docsight_tables::{
    write_table_csv, write_table_html, write_table_json, write_table_markdown, write_table_tsv,
};
use libfuzzer_sys::fuzz_target;

mod support;

const MAX_FUZZ_ROWS: u32 = 32;
const MAX_FUZZ_COLS: u32 = 32;
const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn run_all_exporters(table: &TableBlock) -> (String, String, String, String, Vec<u8>, Vec<u8>) {
    let mut csv = String::new();
    let _ = write_table_csv(table, &mut csv);
    let mut tsv = String::new();
    let _ = write_table_tsv(table, &mut tsv);
    let mut md = String::new();
    let _ = write_table_markdown(table, &mut md);
    let mut html = String::new();
    let _ = write_table_html(table, &mut html);
    let mut json_full = Vec::new();
    let _ = write_table_json(table, false, &mut json_full);
    let mut json_sem = Vec::new();
    let _ = write_table_json(table, true, &mut json_sem);
    (csv, tsv, md, html, json_full, json_sem)
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 4 {
        return;
    }
    let flags = data[0];
    let rows = if flags & 1 != 0 {
        u32::from(data[1]) % (MAX_FUZZ_ROWS + 1)
    } else {
        match data[1] % 4 {
            0 => 0,
            1 => u32::MAX,
            2 => 10_000,
            _ => 1,
        }
    };
    let columns = if flags & 2 != 0 {
        u32::from(data[2]) % (MAX_FUZZ_COLS + 1)
    } else {
        match data[2] % 4 {
            0 => 0,
            1 => u32::MAX,
            2 => 10_000,
            _ => 1,
        }
    };
    let header_rows = u32::from(data[3]) % 4;
    let mut cursor = &data[4..];
    let mut cells = Vec::new();
    let mut index = 0_u32;
    while cursor.len() >= 5 && cells.len() < 128 {
        let row = u32::from(cursor[0]) % (MAX_FUZZ_ROWS + 2);
        let column = u32::from(cursor[1]) % (MAX_FUZZ_COLS + 2);
        let row_span = u32::from(cursor[2] % 6);
        let column_span = u32::from(cursor[3] % 6);
        let text_len = usize::from(cursor[4]).min(cursor.len() - 5);
        let text = String::from_utf8_lossy(&cursor[5..5 + text_len]).into_owned();
        cursor = &cursor[5 + text_len..];
        let Ok(id) = ObjectId::new("cell", DIGEST, &format!("fuzz::tbl::cell[{index}]")) else {
            break;
        };
        cells.push(TableCell {
            id,
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: Some(1),
            continuations: Vec::new(),
            format: CellFormat::default(),
            text,
            blocks: Vec::new(),
            source: SourceSpan::new(format!("fuzz::cell[{index}]")),
        });
        index += 1;
    }
    let table = TableBlock {
        rows,
        columns,
        header_rows,
        cells,
        column_widths_pt: None,
        row_heights_pt: Vec::new(),
        cant_split_rows: Vec::new(),
        detector: Some("fuzz".to_owned()),
    };
    let first = run_all_exporters(&table);
    let second = run_all_exporters(&table);
    assert_eq!(first, second);
});
