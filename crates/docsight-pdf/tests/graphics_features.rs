use docsight_core::{DocsightError, DocumentSource};
use docsight_pdf::PdfDocument;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::io::Write;

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| DocsightError::MalformedDocument {
            message: e.to_string(),
        })?;
    encoder
        .finish()
        .map_err(|e| DocsightError::MalformedDocument {
            message: e.to_string(),
        })
}

fn build_pdf_versioned(version: &str, objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
    let mut pdf = format!("%PDF-{version}\n").into_bytes();
    let mut offsets = Vec::new();
    for (index, (header, stream_data)) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        match stream_data {
            Some(data) => {
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{header}\nstream\n", index + 1).as_bytes(),
                );
                pdf.extend_from_slice(data);
                pdf.extend_from_slice(b"\nendstream\nendobj\n");
            }
            None => {
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{header}\nendobj\n", index + 1).as_bytes(),
                );
            }
        }
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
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

fn build_pdf(objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
    build_pdf_versioned("1.4", objects)
}

fn simple_page_pdf(
    media_box: &str,
    resources: &str,
    content: &[u8],
    extra_objects: &[(String, Option<Vec<u8>>)],
) -> Vec<u8> {
    let mut objects = vec![
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox {media_box} /Resources << {resources} >> /Contents 4 0 R >>"
            ),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.to_vec()),
        ),
    ];
    objects.extend_from_slice(extra_objects);
    build_pdf(&objects)
}

fn pixel_at(raster: &docsight_pdf::RasterizedPage, x: u32, y: u32) -> [u8; 3] {
    let idx = (y as usize * raster.width_px as usize + x as usize) * 3;
    [
        raster.pixels[idx],
        raster.pixels[idx + 1],
        raster.pixels[idx + 2],
    ]
}

fn has_non_white(raster: &docsight_pdf::RasterizedPage) -> bool {
    raster
        .pixels
        .chunks_exact(3)
        .any(|pixel| pixel != [255, 255, 255])
}

fn cff_index_off1(items: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(items.len() as u16).to_be_bytes());
    if items.is_empty() {
        return out;
    }
    out.push(1);
    let mut offset = 1_u8;
    out.push(offset);
    for item in items {
        offset = offset.saturating_add(item.len() as u8);
        out.push(offset);
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn encode_cff_int(value: i32) -> Vec<u8> {
    if (-107..=107).contains(&value) {
        vec![(value + 139) as u8]
    } else if (108..=1131).contains(&value) {
        let v = value - 108;
        vec![((v >> 8) + 247) as u8, (v & 0xFF) as u8]
    } else if (-1131..=-108).contains(&value) {
        let v = -value - 108;
        vec![((v >> 8) + 251) as u8, (v & 0xFF) as u8]
    } else {
        let bytes = value.to_be_bytes();
        vec![29, bytes[0], bytes[1], bytes[2], bytes[3]]
    }
}

fn encode_cff_int_fixed(value: i32) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    vec![29, bytes[0], bytes[1], bytes[2], bytes[3]]
}

fn rect_charstring() -> Vec<u8> {
    let mut cs = Vec::new();
    cs.extend(encode_cff_int(600));
    cs.extend(encode_cff_int(50));
    cs.extend(encode_cff_int(0));
    cs.push(21);
    cs.extend(encode_cff_int(500));
    cs.extend(encode_cff_int(0));
    cs.extend(encode_cff_int(0));
    cs.extend(encode_cff_int(700));
    cs.extend(encode_cff_int(-500));
    cs.extend(encode_cff_int(0));
    cs.push(5);
    cs.push(14);
    cs
}

fn build_simple_cff() -> Vec<u8> {
    let cs_glyph = rect_charstring();
    let endchar: &[u8] = &[14];
    let charstrings = cff_index_off1(&[endchar, &cs_glyph]);
    let charset: &[u8] = &[0, 0, 34];
    let name_index = cff_index_off1(&[b"SampleCff"]);
    let string_index: &[u8] = &[0, 0];
    let global_subrs: &[u8] = &[0, 0];
    let build_top_dict = |charset_off: i32, cs_off: i32| {
        let mut dict = Vec::new();
        dict.extend(encode_cff_int_fixed(charset_off));
        dict.push(15);
        dict.extend(encode_cff_int_fixed(cs_off));
        dict.push(17);
        dict
    };
    let placeholder_dict = build_top_dict(0, 0);
    let placeholder_top_index = cff_index_off1(&[&placeholder_dict]);
    let charset_off = 4
        + name_index.len()
        + placeholder_top_index.len()
        + string_index.len()
        + global_subrs.len();
    let cs_off = charset_off + charset.len();
    let top_dict = build_top_dict(charset_off as i32, cs_off as i32);
    assert_eq!(top_dict.len(), placeholder_dict.len());
    let top_index = cff_index_off1(&[&top_dict]);
    let mut out = vec![1, 0, 4, 1];
    out.extend_from_slice(&name_index);
    out.extend_from_slice(&top_index);
    out.extend_from_slice(string_index);
    out.extend_from_slice(global_subrs);
    out.extend_from_slice(charset);
    out.extend_from_slice(&charstrings);
    out
}

fn build_cid_cff(cid: u16) -> Vec<u8> {
    let cs_glyph = rect_charstring();
    let endchar: &[u8] = &[14];
    let charstrings = cff_index_off1(&[endchar, &cs_glyph]);
    let charset = [0_u8, (cid >> 8) as u8, (cid & 0xFF) as u8];
    let fdselect: &[u8] = &[0, 0, 0];
    let private = {
        let mut p = Vec::new();
        p.extend(encode_cff_int(600));
        p.push(20);
        p
    };
    let build_fd_dict = |priv_size: i32, priv_off: i32| {
        let mut d = Vec::new();
        d.extend(encode_cff_int_fixed(priv_size));
        d.extend(encode_cff_int_fixed(priv_off));
        d.push(18);
        d
    };
    let name_index = cff_index_off1(&[b"SampleCid"]);
    let string_index = cff_index_off1(&[b"Adobe", b"Identity"]);
    let global_subrs: &[u8] = &[0, 0];
    let placeholder_top = {
        let mut d = Vec::new();
        d.extend(encode_cff_int(391));
        d.extend(encode_cff_int(392));
        d.extend(encode_cff_int(0));
        d.push(12);
        d.push(30);
        d.extend(encode_cff_int_fixed(0));
        d.push(15);
        d.extend(encode_cff_int_fixed(0));
        d.push(17);
        d.extend(encode_cff_int_fixed(0));
        d.push(12);
        d.push(36);
        d.extend(encode_cff_int_fixed(0));
        d.push(12);
        d.push(37);
        d
    };
    let placeholder_top_index = cff_index_off1(&[&placeholder_top]);
    let placeholder_fd_dict = build_fd_dict(private.len() as i32, 0);
    let placeholder_fd_index = cff_index_off1(&[&placeholder_fd_dict]);
    let charset_off = 4
        + name_index.len()
        + placeholder_top_index.len()
        + string_index.len()
        + global_subrs.len();
    let cs_off = charset_off + charset.len();
    let fdselect_off = cs_off + charstrings.len();
    let fdarray_off = fdselect_off + fdselect.len();
    let priv_off = fdarray_off + placeholder_fd_index.len();
    let top_dict = {
        let mut d = Vec::new();
        d.extend(encode_cff_int(391));
        d.extend(encode_cff_int(392));
        d.extend(encode_cff_int(0));
        d.push(12);
        d.push(30);
        d.extend(encode_cff_int_fixed(charset_off as i32));
        d.push(15);
        d.extend(encode_cff_int_fixed(cs_off as i32));
        d.push(17);
        d.extend(encode_cff_int_fixed(fdarray_off as i32));
        d.push(12);
        d.push(36);
        d.extend(encode_cff_int_fixed(fdselect_off as i32));
        d.push(12);
        d.push(37);
        d
    };
    let fd_dict = build_fd_dict(private.len() as i32, priv_off as i32);
    assert_eq!(top_dict.len(), placeholder_top.len());
    assert_eq!(fd_dict.len(), placeholder_fd_dict.len());
    let top_index = cff_index_off1(&[&top_dict]);
    let fd_index = cff_index_off1(&[&fd_dict]);
    let mut out = vec![1, 0, 4, 1];
    out.extend_from_slice(&name_index);
    out.extend_from_slice(&top_index);
    out.extend_from_slice(&string_index);
    out.extend_from_slice(global_subrs);
    out.extend_from_slice(&charset);
    out.extend_from_slice(&charstrings);
    out.extend_from_slice(fdselect);
    out.extend_from_slice(&fd_index);
    out.extend_from_slice(&private);
    out
}

fn build_cmap_format4(code_point: u16, glyph_id: u16) -> Vec<u8> {
    let seg_count_x2 = 4_u16;
    let delta = glyph_id.wrapping_sub(code_point) as i16;
    let mut out = Vec::new();
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    out.extend_from_slice(&3_u16.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    out.extend_from_slice(&12_u32.to_be_bytes());
    let sub_len = 16_u16 + 4 * seg_count_x2;
    out.extend_from_slice(&4_u16.to_be_bytes());
    out.extend_from_slice(&sub_len.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&seg_count_x2.to_be_bytes());
    out.extend_from_slice(&4_u16.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&code_point.to_be_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&code_point.to_be_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_be_bytes());
    out.extend_from_slice(&delta.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out
}

fn build_otto_font() -> Vec<u8> {
    let cff = build_simple_cff();
    let mut head = vec![0_u8; 54];
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    let mut hhea = vec![0_u8; 36];
    hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&2_u16.to_be_bytes());
    let mut hmtx = Vec::new();
    hmtx.extend_from_slice(&500_u16.to_be_bytes());
    hmtx.extend_from_slice(&0_i16.to_be_bytes());
    hmtx.extend_from_slice(&600_u16.to_be_bytes());
    hmtx.extend_from_slice(&50_i16.to_be_bytes());
    let mut maxp = vec![0_u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000_u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&2_u16.to_be_bytes());
    let cmap = build_cmap_format4(u16::from(b'A'), 1);

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"CFF ", cff),
        (*b"cmap", cmap),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    let num_tables = tables.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(b"OTTO");
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&64_u16.to_be_bytes());
    out.extend_from_slice(&2_u16.to_be_bytes());
    out.extend_from_slice(&((num_tables * 16) - 64).to_be_bytes());
    let dir_end = 12 + tables.len() * 16;
    let mut cursor = dir_end;
    let mut body = Vec::new();
    for (tag, data) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(&(cursor as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        cursor += data.len();
        while !cursor.is_multiple_of(4) {
            body.push(0);
            cursor += 1;
        }
    }
    out.extend_from_slice(&body);
    out
}

fn build_cmyk_baseline_jpeg(c: u8, m: u8, y: u8, k: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0xFF, 0xD8]);
    out.extend_from_slice(&[
        0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    out.extend(std::iter::repeat_n(1_u8, 64));
    out.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04, 0x01, 0x11, 0x00, 0x02, 0x11,
        0x00, 0x03, 0x11, 0x00, 0x04, 0x11, 0x00,
    ]);
    let mut dc_dht = vec![0xFF, 0xC4, 0x00, 0x1F, 0x00];
    dc_dht.extend_from_slice(&[0, 0, 6, 2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    dc_dht.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    out.extend_from_slice(&dc_dht);
    let mut ac_dht = vec![0xFF, 0xC4, 0x00, 0x14, 0x10];
    ac_dht.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    ac_dht.push(0x00);
    out.extend_from_slice(&ac_dht);
    out.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x0E, 0x04, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x3F,
        0x00,
    ]);
    let mut bit_buf = 0_u64;
    let mut bit_len = 0_u32;
    let mut push_bits = |bits: u32, len: u32, dst: &mut Vec<u8>| {
        bit_buf = (bit_buf << len) | u64::from(bits);
        bit_len += len;
        while bit_len >= 8 {
            bit_len -= 8;
            let byte = ((bit_buf >> bit_len) & 0xFF) as u8;
            dst.push(byte);
            if byte == 0xFF {
                dst.push(0x00);
            }
        }
    };
    let dc_codes: [(u32, u32); 12] = [
        (0b000, 3),
        (0b001, 3),
        (0b010, 3),
        (0b011, 3),
        (0b100, 3),
        (0b101, 3),
        (0b1100, 4),
        (0b1101, 4),
        (0b11100, 5),
        (0b111010, 6),
        (0b1110110, 7),
        (0b11101110, 8),
    ];
    for sample in [c, m, y, k] {
        let diff = (i32::from(sample) - 128) * 8;
        if diff == 0 {
            push_bits(dc_codes[0].0, dc_codes[0].1, &mut out);
        } else {
            let abs = diff.unsigned_abs();
            let cat = 32 - abs.leading_zeros();
            push_bits(dc_codes[cat as usize].0, dc_codes[cat as usize].1, &mut out);
            let encoded = if diff > 0 {
                diff as u32
            } else {
                ((1_i32 << cat) - 1 + diff) as u32
            };
            push_bits(encoded, cat, &mut out);
        }
        push_bits(0, 1, &mut out);
    }
    if bit_len > 0 {
        let pad = 8 - bit_len;
        let byte = (((bit_buf << pad) | ((1_u64 << pad) - 1)) & 0xFF) as u8;
        out.push(byte);
        if byte == 0xFF {
            out.push(0x00);
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

const TINY_RGB_JPEG: &[u8] = &[
    255, 216, 255, 224, 0, 16, 74, 70, 73, 70, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0, 255, 219, 0, 67, 0, 8,
    6, 6, 7, 6, 5, 8, 7, 7, 7, 9, 9, 8, 10, 12, 20, 13, 12, 11, 11, 12, 25, 18, 19, 15, 20, 29, 26,
    31, 30, 29, 26, 28, 28, 32, 36, 46, 39, 32, 34, 44, 35, 28, 28, 40, 55, 41, 44, 48, 49, 52, 52,
    52, 31, 39, 57, 61, 56, 50, 60, 46, 51, 52, 50, 255, 219, 0, 67, 1, 9, 9, 9, 12, 11, 12, 24,
    13, 13, 24, 50, 33, 28, 33, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50,
    50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50,
    50, 50, 50, 50, 50, 50, 50, 50, 50, 255, 192, 0, 17, 8, 0, 2, 0, 2, 3, 1, 34, 0, 2, 17, 1, 3,
    17, 1, 255, 196, 0, 31, 0, 0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6,
    7, 8, 9, 10, 11, 255, 196, 0, 181, 16, 0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125, 1, 2,
    3, 0, 4, 17, 5, 18, 33, 49, 65, 6, 19, 81, 97, 7, 34, 113, 20, 50, 129, 145, 161, 8, 35, 66,
    177, 193, 21, 82, 209, 240, 36, 51, 98, 114, 130, 9, 10, 22, 23, 24, 25, 26, 37, 38, 39, 40,
    41, 42, 52, 53, 54, 55, 56, 57, 58, 67, 68, 69, 70, 71, 72, 73, 74, 83, 84, 85, 86, 87, 88, 89,
    90, 99, 100, 101, 102, 103, 104, 105, 106, 115, 116, 117, 118, 119, 120, 121, 122, 131, 132,
    133, 134, 135, 136, 137, 138, 146, 147, 148, 149, 150, 151, 152, 153, 154, 162, 163, 164, 165,
    166, 167, 168, 169, 170, 178, 179, 180, 181, 182, 183, 184, 185, 186, 194, 195, 196, 197, 198,
    199, 200, 201, 202, 210, 211, 212, 213, 214, 215, 216, 217, 218, 225, 226, 227, 228, 229, 230,
    231, 232, 233, 234, 241, 242, 243, 244, 245, 246, 247, 248, 249, 250, 255, 196, 0, 31, 1, 0, 3,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 255, 196, 0,
    181, 17, 0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119, 0, 1, 2, 3, 17, 4, 5, 33, 49, 6, 18,
    65, 81, 7, 97, 113, 19, 34, 50, 129, 8, 20, 66, 145, 161, 177, 193, 9, 35, 51, 82, 240, 21, 98,
    114, 209, 10, 22, 36, 52, 225, 37, 241, 23, 24, 25, 26, 38, 39, 40, 41, 42, 53, 54, 55, 56, 57,
    58, 67, 68, 69, 70, 71, 72, 73, 74, 83, 84, 85, 86, 87, 88, 89, 90, 99, 100, 101, 102, 103,
    104, 105, 106, 115, 116, 117, 118, 119, 120, 121, 122, 130, 131, 132, 133, 134, 135, 136, 137,
    138, 146, 147, 148, 149, 150, 151, 152, 153, 154, 162, 163, 164, 165, 166, 167, 168, 169, 170,
    178, 179, 180, 181, 182, 183, 184, 185, 186, 194, 195, 196, 197, 198, 199, 200, 201, 202, 210,
    211, 212, 213, 214, 215, 216, 217, 218, 226, 227, 228, 229, 230, 231, 232, 233, 234, 242, 243,
    244, 245, 246, 247, 248, 249, 250, 255, 218, 0, 12, 3, 1, 0, 2, 17, 3, 17, 0, 63, 0, 226, 232,
    162, 138, 249, 147, 247, 19, 255, 217,
];

#[test]
fn opentype_cff_otto_font_extracts_and_renders() -> Result<(), DocsightError> {
    let otto = build_otto_font();
    let content = b"BT /F1 48 Tf 20 20 Td (A) Tj ET";
    for (file_key, subtype_entry) in [("FontFile2", ""), ("FontFile3", "/Subtype /OpenType ")] {
        let extra = vec![
            (
                "<< /Type /Font /Subtype /TrueType /BaseFont /SampleCff /Encoding /WinAnsiEncoding /FirstChar 65 /LastChar 65 /Widths [600] /FontDescriptor 6 0 R >>".to_owned(),
                None,
            ),
            (
                format!(
                    "<< /Type /FontDescriptor /FontName /SampleCff /Flags 32 /{file_key} 7 0 R >>"
                ),
                None,
            ),
            (
                format!("<< {subtype_entry}/Length {} >>", otto.len()),
                Some(otto.clone()),
            ),
        ];
        let pdf = simple_page_pdf("[0 0 120 100]", "/Font << /F1 5 0 R >>", content, &extra);
        let source = DocumentSource::from_bytes(pdf)?;
        let doc = PdfDocument::open(&source)?;
        let page = doc.page(1)?;
        assert_eq!(page.spans[0].text, "A");
        assert!(
            page.warnings
                .iter()
                .all(|w| w.code != "PDF_FONT_OUTLINE_MISSING")
        );
        let raster = doc.rasterize(1, 72, None)?;
        assert!(
            has_non_white(&raster),
            "OTTO font via {file_key} must render ink"
        );
    }
    Ok(())
}

#[test]
fn cidfont_type0_non_identity_cmap_extracts_and_renders() -> Result<(), DocsightError> {
    let cid_cff = build_cid_cff(10);
    let cid_cff_mapped = cid_cff.clone();
    let cmap = b"/CIDInit /ProcSet findresource begin\nbegincmap\n1 begincodespacerange\n<01> <01>\nendcodespacerange\n1 begincidchar\n<01> 10\nendcidchar\nendcmap\n";
    let tounicode = b"/CIDInit /ProcSet findresource begin\nbegincmap\n1 begincodespacerange\n<01> <01>\nendcodespacerange\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap\n";
    let content = b"BT /F1 48 Tf 20 20 Td <01> Tj ET";
    let extra = vec![
        (
            "<< /Type /Font /Subtype /Type0 /BaseFont /SampleCid /Encoding 6 0 R /DescendantFonts [7 0 R] /ToUnicode 10 0 R >>".to_owned(),
            None,
        ),
        (format!("<< /Length {} >>", cmap.len()), Some(cmap.to_vec())),
        (
            "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /SampleCid /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 8 0 R /DW 600 >>".to_owned(),
            None,
        ),
        (
            "<< /Type /FontDescriptor /FontName /SampleCid /Flags 4 /FontFile3 9 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Subtype /CIDFontType0C /Length {} >>", cid_cff.len()),
            Some(cid_cff),
        ),
        (
            format!("<< /Length {} >>", tounicode.len()),
            Some(tounicode.to_vec()),
        ),
    ];
    let pdf = simple_page_pdf("[0 0 120 100]", "/Font << /F1 5 0 R >>", content, &extra);
    let source = DocumentSource::from_bytes(pdf)?;
    let doc = PdfDocument::open(&source)?;
    let page = doc.page(1)?;
    assert_eq!(page.spans[0].text, "A");
    let raster = doc.rasterize(1, 72, None)?;
    assert!(
        has_non_white(&raster),
        "CIDFontType0 non-Identity must render ink"
    );

    let cid_cff = cid_cff_mapped;

    let mut cid_to_gid = vec![0_u8; 11 * 2];
    cid_to_gid[10 * 2] = 0;
    cid_to_gid[10 * 2 + 1] = 1;
    let mapped_extra = vec![
        (
            "<< /Type /Font /Subtype /Type0 /BaseFont /SampleCid /Encoding 6 0 R /DescendantFonts [7 0 R] /ToUnicode 10 0 R >>".to_owned(),
            None,
        ),
        (format!("<< /Length {} >>", cmap.len()), Some(cmap.to_vec())),
        (
            "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /SampleCid /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 8 0 R /CIDToGIDMap 11 0 R /DW 600 >>".to_owned(),
            None,
        ),
        (
            "<< /Type /FontDescriptor /FontName /SampleCid /Flags 4 /FontFile3 9 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Subtype /CIDFontType0C /Length {} >>", cid_cff.len()),
            Some(cid_cff),
        ),
        (
            format!("<< /Length {} >>", tounicode.len()),
            Some(tounicode.to_vec()),
        ),
        (
            format!("<< /Length {} >>", cid_to_gid.len()),
            Some(cid_to_gid),
        ),
    ];
    let mapped_pdf = simple_page_pdf(
        "[0 0 120 100]",
        "/Font << /F1 5 0 R >>",
        content,
        &mapped_extra,
    );
    let mapped_doc = PdfDocument::open(&DocumentSource::from_bytes(mapped_pdf)?)?;
    assert_eq!(mapped_doc.page(1)?.spans[0].text, "A");
    assert!(has_non_white(&mapped_doc.rasterize(1, 72, None)?));

    for bad_encoding in ["/Identity-V", "/90ms-RKSJ-H"] {
        let bad_extra = vec![
            (
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /SampleCid /Encoding {bad_encoding} /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>"
                ),
                None,
            ),
            (
                "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /SampleCid /DW 600 >>".to_owned(),
                None,
            ),
            (
                format!("<< /Length {} >>", tounicode.len()),
                Some(tounicode.to_vec()),
            ),
        ];
        let bad_pdf = simple_page_pdf(
            "[0 0 120 100]",
            "/Font << /F1 5 0 R >>",
            content,
            &bad_extra,
        );
        let bad_source = DocumentSource::from_bytes(bad_pdf)?;
        assert!(matches!(
            PdfDocument::open(&bad_source)?.page(1),
            Err(DocsightError::UnsupportedFeature { .. })
        ));
    }

    let usecmap = b"begincmap /BaseCMap usecmap endcmap";
    let usecmap_extra = vec![
        (
            "<< /Type /Font /Subtype /Type0 /BaseFont /SampleCid /Encoding 6 0 R /DescendantFonts [7 0 R] /ToUnicode 8 0 R >>".to_owned(),
            None,
        ),
        (format!("<< /Length {} >>", usecmap.len()), Some(usecmap.to_vec())),
        (
            "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /SampleCid /DW 600 >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", tounicode.len()),
            Some(tounicode.to_vec()),
        ),
    ];
    let usecmap_pdf = simple_page_pdf(
        "[0 0 120 100]",
        "/Font << /F1 5 0 R >>",
        content,
        &usecmap_extra,
    );
    let usecmap_source = DocumentSource::from_bytes(usecmap_pdf)?;
    assert!(matches!(
        PdfDocument::open(&usecmap_source)?.page(1),
        Err(DocsightError::UnsupportedFeature { .. })
    ));
    Ok(())
}

#[test]
fn type3_charprocs_render_colored_uncolored_and_guard_cycles() -> Result<(), DocsightError> {
    let proc_d0 = b"1000 0 d0 0 0 1 rg 0 0 800 800 re f";
    let proc_d1 = b"1000 0 0 0 800 800 d1 0 0 1 rg 0 0 800 800 re f";
    let tounicode = b"/CIDInit /ProcSet findresource begin\nbegincmap\n1 begincodespacerange\n<41> <42>\nendcodespacerange\n1 beginbfrange\n<41> <42> <0041>\nendbfrange\nendcmap\n";
    let content = b"1 0 0 rg BT /F1 50 Tf 10 20 Td (AB) Tj ET";
    let extra = vec![
        (
            "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] /FirstChar 65 /LastChar 66 /Widths [1000 1000] /Encoding << /Type /Encoding /Differences [65 /BoxA /BoxB] >> /CharProcs << /BoxA 6 0 R /BoxB 7 0 R >> /ToUnicode 8 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", proc_d0.len()),
            Some(proc_d0.to_vec()),
        ),
        (
            format!("<< /Length {} >>", proc_d1.len()),
            Some(proc_d1.to_vec()),
        ),
        (
            format!("<< /Length {} >>", tounicode.len()),
            Some(tounicode.to_vec()),
        ),
    ];
    let pdf = simple_page_pdf("[0 0 150 100]", "/Font << /F1 5 0 R >>", content, &extra);
    let source = DocumentSource::from_bytes(pdf)?;
    let doc = PdfDocument::open(&source)?;
    let page = doc.page(1)?;
    assert_eq!(page.spans[0].text, "AB");
    assert!(
        page.warnings
            .iter()
            .all(|w| w.code != "PDF_FONT_OUTLINE_MISSING")
    );
    let raster = doc.rasterize(1, 72, None)?;
    assert_eq!(
        pixel_at(&raster, 30, 60),
        [0, 0, 255],
        "d0 glyph keeps its own blue fill"
    );
    assert_eq!(
        pixel_at(&raster, 80, 60),
        [255, 0, 0],
        "d1 glyph uses caller red fill"
    );

    let svg_data = doc.svg_page_data(1)?;
    assert_eq!(svg_data.type3_text_op_indices.len(), 1);

    let cycle_proc = b"1000 0 d0 BT /F1 1 Tf (A) Tj ET";
    let cycle_extra = vec![
        (
            "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] /FirstChar 65 /LastChar 65 /Widths [1000] /Encoding << /Type /Encoding /Differences [65 /Loop] >> /CharProcs << /Loop 6 0 R >> /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", cycle_proc.len()),
            Some(cycle_proc.to_vec()),
        ),
    ];
    let cycle_pdf = simple_page_pdf(
        "[0 0 100 100]",
        "/Font << /F1 5 0 R >>",
        b"BT /F1 20 Tf 10 20 Td (A) Tj ET",
        &cycle_extra,
    );
    let cycle_source = DocumentSource::from_bytes(cycle_pdf)?;
    assert!(matches!(
        PdfDocument::open(&cycle_source)?.page(1),
        Err(DocsightError::MalformedDocument { .. })
    ));

    let mut depth_extra = Vec::new();
    let count = 18_usize;
    let first_proc_obj = 5 + count;
    for i in 0..count {
        let proc_obj = first_proc_obj + i;
        let resources = if i + 1 < count {
            format!(" /Resources << /Font << /FN {} 0 R >> >>", 5 + i + 1)
        } else {
            String::new()
        };
        depth_extra.push((
            format!(
                "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] /FirstChar 65 /LastChar 65 /Widths [1000] /Encoding << /Type /Encoding /Differences [65 /G{i}] >> /CharProcs << /G{i} {proc_obj} 0 R >>{resources} >>"
            ),
            None,
        ));
    }
    for i in 0..count {
        let body = if i + 1 < count {
            "1000 0 d0 BT /FN 1 Tf (A) Tj ET"
        } else {
            "1000 0 d0 0 0 500 500 re f"
        };
        depth_extra.push((
            format!("<< /Length {} >>", body.len()),
            Some(body.as_bytes().to_vec()),
        ));
    }
    let depth_pdf = simple_page_pdf(
        "[0 0 100 100]",
        "/Font << /F1 5 0 R >>",
        b"BT /F1 20 Tf 10 20 Td (A) Tj ET",
        &depth_extra,
    );
    let depth_source = DocumentSource::from_bytes(depth_pdf)?;
    assert!(matches!(
        PdfDocument::open(&depth_source)?.page(1),
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

#[test]
fn pdf_version_2_0_accepted_and_invalid_versions_rejected() -> Result<(), DocsightError> {
    let content = b"BT /F1 12 Tf 10 40 Td (Version check) Tj ET";
    let objects = vec![
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.to_vec()),
        ),
        ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(), None),
    ];
    let source = DocumentSource::from_bytes(build_pdf_versioned("2.0", &objects))?;
    let doc = PdfDocument::open(&source)?;
    let page = doc.page(1)?;
    assert_eq!(page.spans[0].text, "Version check");

    for invalid in ["0.9", "2.1", "3.0"] {
        let bad = DocumentSource::from_bytes(build_pdf_versioned(invalid, &objects))?;
        assert!(matches!(
            PdfDocument::open(&bad),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }
    Ok(())
}

#[test]
fn double_quote_text_operator_updates_spacing_and_moves_line() -> Result<(), DocsightError> {
    let content = b"BT /F1 10 Tf 14 TL 20 80 Td (Top) Tj 2 1 (A B) \" ET";
    let extra = vec![(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        None,
    )];
    let pdf = simple_page_pdf("[0 0 200 100]", "/Font << /F1 5 0 R >>", content, &extra);
    let source = DocumentSource::from_bytes(pdf)?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans.len(), 2);
    assert_eq!(page.spans[0].text, "Top");
    assert_eq!(page.spans[1].text, "A B");
    assert!((page.spans[1].baseline_y_pt - page.spans[0].baseline_y_pt - 14.0).abs() < 0.01);
    let plain = b"BT /F1 10 Tf 14 TL 20 80 Td (Top) Tj 0 0 (A B) \" ET";
    let plain_pdf = simple_page_pdf("[0 0 200 100]", "/Font << /F1 5 0 R >>", plain, &extra);
    let plain_page = PdfDocument::open(&DocumentSource::from_bytes(plain_pdf)?)?.page(1)?;
    assert!(
        (page.spans[1].bbox.width() - plain_page.spans[1].bbox.width() - 5.0).abs() < 0.01,
        "aw=2 on 1 space + ac=1 on 3 glyphs must widen span by 5 pt"
    );
    Ok(())
}

#[test]
fn inline_images_support_rgb_flate_gray_and_stencil_mask() -> Result<(), DocsightError> {
    let flate_rgb = zlib_compress(&[10, 200, 30])?;
    let mut content = Vec::new();
    content.extend_from_slice(b"q 20 0 0 20 10 70 cm BI /W 1 /H 1 /BPC 8 /CS /RGB ID ");
    content.extend_from_slice(&[200, 40, 20]);
    content.extend_from_slice(b" EI Q ");
    content.extend_from_slice(b"q 20 0 0 20 40 70 cm BI /W 1 /H 1 /BPC 8 /CS /RGB /F /Fl ID ");
    content.extend_from_slice(&flate_rgb);
    content.extend_from_slice(b" EI Q ");
    content.extend_from_slice(b"q 20 0 0 20 70 70 cm BI /W 1 /H 1 /BPC 8 /CS /G ID ");
    content.push(100);
    content.extend_from_slice(b" EI Q ");
    content.extend_from_slice(b"q 0 1 0 rg 20 0 0 20 100 70 cm BI /W 2 /H 1 /IM true ID ");
    content.push(0b0100_0000);
    content.extend_from_slice(b" EI Q");
    let pdf = simple_page_pdf("[0 0 140 100]", "", &content, &[]);
    let source = DocumentSource::from_bytes(pdf)?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert_eq!(pixel_at(&raster, 20, 20), [200, 40, 20]);
    assert_eq!(pixel_at(&raster, 50, 20), [10, 200, 30]);
    assert_eq!(pixel_at(&raster, 80, 20), [100, 100, 100]);
    assert_eq!(pixel_at(&raster, 105, 20), [0, 255, 0]);
    assert_eq!(pixel_at(&raster, 115, 20), [255, 255, 255]);
    Ok(())
}

#[test]
fn icc_based_uses_alternate_with_warning_and_fails_without_alternate() -> Result<(), DocsightError>
{
    let content = b"q /Cs1 cs 1 0 0 sc 0 0 100 100 re f Q";
    let with_alt = vec![(
        "<< /N 3 /Alternate /DeviceRGB /Length 4 >>".to_owned(),
        Some(b"icc!".to_vec()),
    )];
    let pdf_alt = simple_page_pdf(
        "[0 0 100 100]",
        "/ColorSpace << /Cs1 [/ICCBased 5 0 R] >>",
        content,
        &with_alt,
    );
    let doc_alt = PdfDocument::open(&DocumentSource::from_bytes(pdf_alt)?)?;
    let raster = doc_alt.rasterize(1, 72, None)?;
    assert_eq!(pixel_at(&raster, 50, 50), [255, 0, 0]);
    assert!(
        raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_ICC_ALTERNATE_USED")
    );

    let without_alt = vec![("<< /N 3 /Length 4 >>".to_owned(), Some(b"icc!".to_vec()))];
    let pdf_no_alt = simple_page_pdf(
        "[0 0 100 100]",
        "/ColorSpace << /Cs1 [/ICCBased 5 0 R] >>",
        content,
        &without_alt,
    );
    let doc_no_alt = PdfDocument::open(&DocumentSource::from_bytes(pdf_no_alt)?)?;
    assert!(matches!(
        doc_no_alt.rasterize(1, 72, None),
        Err(DocsightError::UnsupportedFeature { .. })
    ));
    Ok(())
}

#[test]
fn separation_and_devicen_evaluate_functions_for_vectors_and_images() -> Result<(), DocsightError> {
    let content = b"q /Sep cs 0.5 sc 0 0 40 100 re f Q q /DevN cs 1 0.5 sc 40 0 40 100 re f Q q /NoneCs cs 1 sc 0 0 100 100 re f Q q /AllCs cs 1 sc 0 0 10 10 re f Q q 20 0 0 100 80 0 cm /Im0 Do Q";
    let ps_func = b"{ 1 exch sub 0.0 }";
    let sampled = [0_u8, 255];
    let extra = vec![
        (
            "<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1] /Length {} >>",
                ps_func.len()
            ),
            Some(ps_func.to_vec()),
        ),
        (
            format!(
                "<< /FunctionType 0 /Domain [0 1] /Range [0 1] /Size [2] /BitsPerSample 8 /Length {} >>",
                sampled.len()
            ),
            Some(sampled.to_vec()),
        ),
        (
            "<< /FunctionType 3 /Domain [0 1] /Functions [7 0 R 7 0 R] /Bounds [0.5] /Encode [0 1 0 1] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace [/Separation /Spot /DeviceGray 8 0 R] /Length 1 >>".to_owned(),
            Some(vec![255]),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 100 100]",
        "/ColorSpace << /Sep [/Separation /Brand /DeviceRGB 5 0 R] /DevN [/DeviceN [/InkA /InkB] /DeviceRGB 6 0 R] /NoneCs [/Separation /None /DeviceRGB 5 0 R] /AllCs [/Separation /All /DeviceCMYK << /FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [0 0 0 0] /N 1 >>] >> /XObject << /Im0 9 0 R >>",
        content,
        &extra,
    );
    let source = DocumentSource::from_bytes(pdf)?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert_eq!(pixel_at(&raster, 20, 50), [128, 0, 128]);
    assert_eq!(pixel_at(&raster, 60, 50), [255, 128, 0]);
    assert_eq!(pixel_at(&raster, 90, 50), [255, 255, 255]);
    assert_eq!(pixel_at(&raster, 5, 95), [0, 0, 0]);

    let bad_func_pdf = simple_page_pdf(
        "[0 0 100 100]",
        "/ColorSpace << /Bad [/Separation /Spot /DeviceGray << /FunctionType 99 /Domain [0 1] >>] >>",
        b"/Bad cs 1 sc 0 0 50 50 re f",
        &[],
    );
    assert!(
        PdfDocument::open(&DocumentSource::from_bytes(bad_func_pdf)?)?
            .rasterize(1, 72, None)
            .is_err()
    );
    Ok(())
}

#[test]
fn image_mask_and_explicit_stream_mask_render_transparent_regions() -> Result<(), DocsightError> {
    let content = b"q 0 1 0 rg 40 0 0 40 10 30 cm /MaskDefault Do Q q 0 0 1 rg 40 0 0 40 50 30 cm /MaskInverted Do Q q 40 0 0 40 90 30 cm /MaskedImg Do Q";
    let extra = vec![
        (
            "<< /Type /XObject /Subtype /Image /ImageMask true /Width 2 /Height 1 /BitsPerComponent 1 /Decode [0 1] /Length 1 >>".to_owned(),
            Some(vec![0b0100_0000]),
        ),
        (
            "<< /Type /XObject /Subtype /Image /ImageMask true /Width 2 /Height 1 /BitsPerComponent 1 /Decode [1 0] /Length 1 >>".to_owned(),
            Some(vec![0b0100_0000]),
        ),
        (
            "<< /Type /XObject /Subtype /Image /ImageMask true /Width 2 /Height 1 /BitsPerComponent 1 /Length 1 >>".to_owned(),
            Some(vec![0b0100_0000]),
        ),
        (
            "<< /Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Mask 7 0 R /Length 6 >>".to_owned(),
            Some(vec![255, 0, 0, 255, 0, 0]),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 140 100]",
        "/XObject << /MaskDefault 5 0 R /MaskInverted 6 0 R /MaskedImg 8 0 R >>",
        content,
        &extra,
    );
    let source = DocumentSource::from_bytes(pdf)?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert_eq!(pixel_at(&raster, 20, 50), [0, 255, 0]);
    assert_eq!(pixel_at(&raster, 40, 50), [255, 255, 255]);
    assert_eq!(pixel_at(&raster, 60, 50), [255, 255, 255]);
    assert_eq!(pixel_at(&raster, 80, 50), [0, 0, 255]);
    assert_eq!(pixel_at(&raster, 100, 50), [255, 0, 0]);
    assert_eq!(pixel_at(&raster, 120, 50), [255, 255, 255]);
    Ok(())
}

#[test]
fn non_identity_decode_applies_to_dct_and_jpx_images() -> Result<(), DocsightError> {
    let rgb_id_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/XObject << /Im0 5 0 R >>",
        b"q 40 0 0 40 0 0 cm /Im0 Do Q",
        &[(
            format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>",
                TINY_RGB_JPEG.len()
            ),
            Some(TINY_RGB_JPEG.to_vec()),
        )],
    );
    let rgb_inv_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/XObject << /Im0 5 0 R >>",
        b"q 40 0 0 40 0 0 cm /Im0 Do Q",
        &[(
            format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Decode [1 0 1 0 1 0] /Length {} >>",
                TINY_RGB_JPEG.len()
            ),
            Some(TINY_RGB_JPEG.to_vec()),
        )],
    );
    let rgb_id =
        PdfDocument::open(&DocumentSource::from_bytes(rgb_id_pdf)?)?.rasterize(1, 72, None)?;
    let rgb_inv =
        PdfDocument::open(&DocumentSource::from_bytes(rgb_inv_pdf)?)?.rasterize(1, 72, None)?;
    let p_id = pixel_at(&rgb_id, 10, 10);
    let p_inv = pixel_at(&rgb_inv, 10, 10);
    assert_eq!(p_inv, [255 - p_id[0], 255 - p_id[1], 255 - p_id[2]]);

    let cmyk_jpeg = build_cmyk_baseline_jpeg(255, 0, 255, 0);
    let cmyk_inv_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/XObject << /Im0 5 0 R >>",
        b"q 40 0 0 40 0 0 cm /Im0 Do Q",
        &[(
            format!(
                "<< /Type /XObject /Subtype /Image /Width 8 /Height 8 /ColorSpace /DeviceCMYK /BitsPerComponent 8 /Filter /DCTDecode /Decode [1 0 1 0 1 0 1 0] /Length {} >>",
                cmyk_jpeg.len()
            ),
            Some(cmyk_jpeg),
        )],
    );
    let cmyk_inv =
        PdfDocument::open(&DocumentSource::from_bytes(cmyk_inv_pdf)?)?.rasterize(1, 72, None)?;
    let p_cmyk = pixel_at(&cmyk_inv, 20, 20);
    assert!(
        p_cmyk[0] < 15 && p_cmyk[1] < 15 && p_cmyk[2] < 15,
        "inverted Adobe CMYK (255,0,255,0) -> (0,255,0,255) -> black, got {p_cmyk:?}"
    );

    let jpx_cmyk_bytes = include_bytes!("fixtures/cmyk.jp2");
    let jpx_id_pdf = simple_page_pdf(
        "[0 0 50 10]",
        "/XObject << /Im0 5 0 R >>",
        b"q 50 0 0 10 0 0 cm /Im0 Do Q",
        &[(
            format!(
                "<< /Type /XObject /Subtype /Image /Width 5 /Height 1 /ColorSpace /DeviceCMYK /BitsPerComponent 8 /Filter /JPXDecode /Length {} >>",
                jpx_cmyk_bytes.len()
            ),
            Some(jpx_cmyk_bytes.to_vec()),
        )],
    );
    let jpx_inv_pdf = simple_page_pdf(
        "[0 0 50 10]",
        "/XObject << /Im0 5 0 R >>",
        b"q 50 0 0 10 0 0 cm /Im0 Do Q",
        &[(
            format!(
                "<< /Type /XObject /Subtype /Image /Width 5 /Height 1 /ColorSpace /DeviceCMYK /BitsPerComponent 8 /Filter /JPXDecode /Decode [1 0 1 0 1 0 1 0] /Length {} >>",
                jpx_cmyk_bytes.len()
            ),
            Some(jpx_cmyk_bytes.to_vec()),
        )],
    );
    let jpx_id =
        PdfDocument::open(&DocumentSource::from_bytes(jpx_id_pdf)?)?.rasterize(1, 72, None)?;
    let jpx_inv =
        PdfDocument::open(&DocumentSource::from_bytes(jpx_inv_pdf)?)?.rasterize(1, 72, None)?;
    assert_ne!(pixel_at(&jpx_id, 5, 5), pixel_at(&jpx_inv, 5, 5));
    assert_eq!(pixel_at(&jpx_id, 5, 5), [255, 255, 255]);
    assert_eq!(pixel_at(&jpx_inv, 5, 5), [0, 0, 0]);
    Ok(())
}

#[test]
fn cyclic_and_nested_color_spaces_fail_closed() -> Result<(), DocsightError> {
    let content = b"q /Cs1 cs 0.5 sc 0 0 20 20 re f Q";
    let sep_cycle = vec![
        ("[/Separation /Spot 5 0 R 6 0 R]".to_owned(), None),
        (
            "<< /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 1 1] /N 1 >>".to_owned(),
            None,
        ),
    ];
    let sep_cycle_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /Cs1 5 0 R >>",
        content,
        &sep_cycle,
    );
    let sep_cycle_doc = PdfDocument::open(&DocumentSource::from_bytes(sep_cycle_pdf)?)?;
    assert!(matches!(
        sep_cycle_doc.rasterize(1, 72, None),
        Err(DocsightError::MalformedDocument { .. } | DocsightError::MalformedDocumentAt { .. })
    ));

    let indexed_cycle = vec![("[/Indexed 5 0 R 0 ()]".to_owned(), None)];
    let indexed_cycle_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /Cs1 5 0 R >>",
        content,
        &indexed_cycle,
    );
    let indexed_cycle_doc = PdfDocument::open(&DocumentSource::from_bytes(indexed_cycle_pdf)?)?;
    assert!(matches!(
        indexed_cycle_doc.rasterize(1, 72, None),
        Err(DocsightError::MalformedDocument { .. } | DocsightError::MalformedDocumentAt { .. })
    ));

    let nested_icc = vec![
        (
            "<< /N 3 /Alternate [/Separation /Spot [/ICCBased 6 0 R] 7 0 R] /Length 4 >>"
                .to_owned(),
            Some(b"icc!".to_vec()),
        ),
        (
            "<< /N 3 /Alternate /DeviceRGB /Length 4 >>".to_owned(),
            Some(b"icc!".to_vec()),
        ),
        (
            "<< /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 1 1] /N 1 >>".to_owned(),
            None,
        ),
    ];
    let nested_icc_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /Cs1 [/ICCBased 5 0 R] >>",
        content,
        &nested_icc,
    );
    let nested_icc_doc = PdfDocument::open(&DocumentSource::from_bytes(nested_icc_pdf)?)?;
    assert!(matches!(
        nested_icc_doc.rasterize(1, 72, None),
        Err(DocsightError::MalformedDocument { .. } | DocsightError::MalformedDocumentAt { .. })
    ));

    let mut deep_extra = Vec::new();
    let depth = 18_usize;
    let fn_obj = 5 + depth;
    for i in 0..depth {
        let alt = if i + 1 < depth {
            format!("{} 0 R", 5 + i + 1)
        } else {
            "/DeviceGray".to_owned()
        };
        deep_extra.push((format!("[/Separation /S{i} {alt} {fn_obj} 0 R]"), None));
    }
    deep_extra.push((
        "<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >>".to_owned(),
        None,
    ));
    let deep_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /Cs1 5 0 R >>",
        content,
        &deep_extra,
    );
    let deep_doc = PdfDocument::open(&DocumentSource::from_bytes(deep_pdf)?)?;
    assert!(matches!(
        deep_doc.rasterize(1, 72, None),
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

#[test]
fn smask_icc_alternate_emits_warning() -> Result<(), DocsightError> {
    let extra = vec![
        (
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 6 0 R /Length 3 >>".to_owned(),
            Some(vec![255, 0, 0]),
        ),
        (
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace [/ICCBased 7 0 R] /BitsPerComponent 8 /Length 1 >>".to_owned(),
            Some(vec![128]),
        ),
        (
            "<< /N 1 /Alternate /DeviceGray /Length 4 >>".to_owned(),
            Some(b"icc!".to_vec()),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 20 20]",
        "/XObject << /Im0 5 0 R >>",
        b"q 20 0 0 20 0 0 cm /Im0 Do Q",
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
    let raster = doc.rasterize(1, 72, None)?;
    assert!(
        raster
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_ICC_ALTERNATE_USED"),
        "expected PDF_ICC_ALTERNATE_USED warning, got {:?}",
        raster.warnings
    );
    Ok(())
}
