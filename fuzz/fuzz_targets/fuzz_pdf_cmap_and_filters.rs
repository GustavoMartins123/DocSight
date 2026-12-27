#![no_main]

use docsight_core::{DocumentSource, ResourceBudget};
use docsight_pdf::{PdfDocument, stream_probe};
use libfuzzer_sys::fuzz_target;

mod support;

const FILTERS: [&str; 12] = [
    "FlateDecode",
    "Fl",
    "ASCII85Decode",
    "A85",
    "ASCIIHexDecode",
    "AHx",
    "LZWDecode",
    "LZW",
    "RunLengthDecode",
    "RL",
    "CCITTFaxDecode",
    "JBIG2Decode",
];

const PREDICTORS: [i64; 8] = [1, 2, 10, 11, 12, 13, 14, 15];

fn pdf_with_tounicode(cmap: &[u8]) -> Vec<u8> {
    let content = b"BT /F1 12 Tf 10 100 Td <00010002> Tj ET";
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type0 /BaseFont /Synthetic /Encoding /Identity-H /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Synthetic /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>] /ToUnicode 6 0 R >>".to_vec(),
        {
            let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
            stream.extend_from_slice(content);
            stream.extend_from_slice(b"\nendstream");
            stream
        },
        {
            let mut stream = format!("<< /Length {} >>\nstream\n", cmap.len()).into_bytes();
            stream.extend_from_slice(cmap);
            stream.extend_from_slice(b"\nendstream");
            stream
        },
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 4 {
        return;
    }
    let mode = data[0];
    let max_output = Some(1024 * 1024_u64);
    match mode % 4 {
        0 => {
            let sample_len = usize::from(data[1] % 32).min(data.len() - 2);
            let cmap = &data[2 + sample_len..];
            let sample = &data[2..2 + sample_len];
            let first = stream_probe::parse_and_decode_to_unicode(cmap, sample);
            let second = stream_probe::parse_and_decode_to_unicode(cmap, sample);
            match (first, second) {
                (Ok(a), Ok(b)) => assert_eq!(a, b),
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                results => panic!("non-deterministic ToUnicode CMap parse: {results:?}"),
            }
            let _ = stream_probe::parse_cid_cmap_bytes(cmap);
        }
        1 => {
            let count = (usize::from(data[1]) % 4) + 1;
            if data.len() < 4 + count {
                return;
            }
            let chain: Vec<&str> = data[4..4 + count]
                .iter()
                .map(|byte| FILTERS[usize::from(*byte) % FILTERS.len()])
                .collect();
            let pred_flag = data[2];
            let predictor = if pred_flag & 1 != 0 {
                let pred = PREDICTORS[usize::from(pred_flag >> 1) % PREDICTORS.len()];
                let colors = i64::from((data[3] & 3) + 1);
                let bpc = match (data[3] >> 2) & 3 {
                    0 => 1,
                    1 => 4,
                    2 => 8,
                    _ => 16,
                };
                let columns = i64::from((data[3] >> 4) + 1);
                Some((pred, colors, bpc, columns))
            } else {
                None
            };
            let early_change = Some(i64::from(pred_flag & 2 == 0));
            let payload = &data[4 + count..];
            let _ = stream_probe::decode_filtered_stream(
                &chain,
                predictor,
                early_change,
                payload,
                max_output,
            );
        }
        2 => {
            let pdf = pdf_with_tounicode(&data[1..]);
            let budget = ResourceBudget {
                max_objects: Some(256),
                max_pages: Some(4),
                max_memory_bytes: Some(1024 * 1024),
                ..ResourceBudget::default()
            };
            if let Ok(source) = DocumentSource::from_bytes(pdf)
                && let Ok(doc) = PdfDocument::open_with_budget(&source, &budget)
            {
                let _ = doc.page(1);
            }
        }
        _ => {
            let f0 = FILTERS[usize::from(data[1]) % FILTERS.len()];
            let f1 = FILTERS[usize::from(data[2]) % FILTERS.len()];
            let payload = &data[3..];
            let _ =
                stream_probe::decode_filtered_stream(&[f0, f1], None, Some(1), payload, max_output);
            let _ = stream_probe::parse_and_decode_to_unicode(payload, &[0x00, 0x01, 0x41]);
        }
    }
});
