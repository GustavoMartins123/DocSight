#![no_main]

use docsight_core::{DocumentSource, ResourceBudget};
use docsight_pdf::PdfDocument;
use libfuzzer_sys::fuzz_target;

mod support;

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn build_pdf_with_encrypt_and_objstm(
    encrypt_dict: &str,
    id_hex: &str,
    objstm_dict_extra: &str,
    objstm_payload: &[u8],
) -> Vec<u8> {
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut offsets = vec![0_usize];
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>".to_vec(),
        encrypt_dict.as_bytes().to_vec(),
        {
            let mut stream = format!(
                "<< /Type /ObjStm /Length {} {objstm_dict_extra} >>\nstream\n",
                objstm_payload.len()
            )
            .into_bytes();
            stream.extend_from_slice(objstm_payload);
            stream.extend_from_slice(b"\nendstream");
            stream
        },
    ];
    for (index, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Encrypt 4 0 R /ID [<{id_hex}><{id_hex}>] >>\nstartxref\n{xref_offset}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    pdf
}

fn build_objstm_xref_pdf(
    encrypt_dict: Option<&str>,
    objstm_dict_extra: &str,
    objstm_payload: &[u8],
) -> Vec<u8> {
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let obj1_off = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let obj2_off = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let obj3_off = pdf.len();
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /Length {} {objstm_dict_extra} >>\nstream\n",
            objstm_payload.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(objstm_payload);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    let mut encrypt_entry = String::new();
    let mut size = 4_u32;
    let mut extra_entry = Vec::new();
    if let Some(dict) = encrypt_dict {
        let enc_off = pdf.len();
        pdf.extend_from_slice(format!("4 0 obj\n{dict}\nendobj\n").as_bytes());
        encrypt_entry = " /Encrypt 4 0 R /ID [<00112233><00112233>]".to_owned();
        extra_entry.extend_from_slice(&[1, (enc_off >> 8) as u8, enc_off as u8, 0]);
        size = 5;
    }
    let mut xref_data = Vec::new();
    xref_data.extend_from_slice(&[0, 0, 0, 0]);
    xref_data.extend_from_slice(&[1, (obj1_off >> 8) as u8, obj1_off as u8, 0]);
    xref_data.extend_from_slice(&[1, (obj2_off >> 8) as u8, obj2_off as u8, 0]);
    xref_data.extend_from_slice(&[2, 0, 3, 0]);
    xref_data.extend_from_slice(&extra_entry);
    let xref_obj_num = size;
    let xref_off = pdf.len();
    pdf.extend_from_slice(
        format!(
            "{xref_obj_num} 0 obj\n<< /Type /XRef /Size {} /Root 1 0 R{encrypt_entry} /W [1 2 1] /Length {} >>\nstream\n",
            size + 1,
            xref_data.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&xref_data);
    pdf.extend_from_slice(&[1, (xref_off >> 8) as u8, xref_off as u8, 0]);
    pdf.extend_from_slice(b"\nendstream\nendobj\nstartxref\n");
    pdf.extend_from_slice(format!("{xref_off}\n%%EOF\n").as_bytes());
    let _ = obj3_off;
    pdf
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 4 {
        return;
    }
    let mode = data[0];
    let v = match data[1] % 6 {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 5,
        4 => 0,
        _ => i64::from(data[1]),
    };
    let r = match data[2] % 7 {
        0 => 2,
        1 => 3,
        2 => 4,
        3 => 5,
        4 => 6,
        5 => 1,
        _ => i64::from(data[2]),
    };
    let length = match data[3] % 4 {
        0 => 40,
        1 => 128,
        2 => 256,
        _ => i64::from(data[3]) * 8,
    };
    let rest = &data[4..];
    let pw_len = rest.len().min(usize::from(data[0] % 32));
    let password = &rest[..pw_len];
    let payload = &rest[pw_len..];
    let o_len = payload.len().min(48);
    let o_hex = hex_encode(&payload[..o_len]);
    let u_src = &payload[o_len..];
    let u_len = u_src.len().min(48);
    let u_hex = hex_encode(&u_src[..u_len]);
    let tail = &u_src[u_len..];
    let id_hex = hex_encode(&tail[..tail.len().min(16)]);
    let cf_block = match mode & 3 {
        0 => "",
        1 => " /CF << /StdCF << /CFM /V2 /Length 16 >> >> /StmF /StdCF /StrF /StdCF",
        2 => " /CF << /StdCF << /CFM /AESV2 /Length 16 >> >> /StmF /StdCF /StrF /StdCF",
        _ => " /CF << /StdCF << /CFM /AESV3 /Length 32 >> >> /StmF /StdCF /StrF /StdCF",
    };
    let encrypt_dict = format!(
        "<< /Filter /Standard /V {v} /R {r} /P -4 /Length {length} /O <{o_hex}> /U <{u_hex}> /OE <{o_hex}> /UE <{u_hex}> /Perms <{id_hex}>{cf_block} >>"
    );
    let n = i64::from(mode >> 4);
    let first = i64::from(data[2]);
    let objstm_extra = format!("/N {n} /First {first}");
    let budget = ResourceBudget {
        max_objects: Some(4096),
        max_pages: Some(32),
        max_memory_bytes: Some(2 * 1024 * 1024),
        ..ResourceBudget::default()
    };
    let pdf_bytes = match mode % 3 {
        0 => build_pdf_with_encrypt_and_objstm(&encrypt_dict, &id_hex, &objstm_extra, tail),
        1 => build_objstm_xref_pdf(Some(&encrypt_dict), &objstm_extra, tail),
        _ => build_objstm_xref_pdf(None, &objstm_extra, payload),
    };
    if let Ok(source) = DocumentSource::from_bytes(pdf_bytes)
        && let Ok(doc) = PdfDocument::open_with_password_and_budget(&source, password, &budget)
    {
        let _ = doc.page(1);
        let _ = doc.to_document();
    }
    if let Ok(source) = DocumentSource::from_bytes(data.to_vec())
        && let Ok(doc) = PdfDocument::open_with_password_and_budget(&source, password, &budget)
    {
        let _ = doc.page(1);
    }
});
