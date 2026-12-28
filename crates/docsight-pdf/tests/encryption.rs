use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
use docsight_core::{DocsightError, DocumentSource};
use docsight_pdf::PdfDocument;
use flate2::{Compression, write::ZlibEncoder};
use md5::{Digest, Md5};
use rc4::{Rc4, StreamCipher};
use sha2::{Sha256, Sha384, Sha512};
use std::io::Write;
use std::path::PathBuf;

const PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

const OWNER_VALUE: [u8; 32] = [
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00,
    0x0F, 0x1E, 0x2D, 0x3C, 0x4B, 0x5A, 0x69, 0x78, 0x87, 0x96, 0xA5, 0xB4, 0xC3, 0xD2, 0xE1, 0xF0,
];

const FILE_ID: [u8; 16] = [
    0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE, 0xAF,
];

const PERMISSIONS: i32 = -60;

fn padded(password: &[u8]) -> [u8; 32] {
    let mut value = [0_u8; 32];
    let copied = password.len().min(32);
    value[..copied].copy_from_slice(&password[..copied]);
    value[copied..].copy_from_slice(&PADDING[..32 - copied]);
    value
}

fn file_key(password: &[u8], revision: u8, key_bytes: usize) -> Vec<u8> {
    let mut hasher = Md5::new();
    hasher.update(padded(password));
    hasher.update(OWNER_VALUE);
    hasher.update(PERMISSIONS.to_le_bytes());
    hasher.update(FILE_ID);
    let mut digest = hasher.finalize();
    if revision >= 3 {
        for _ in 0..50 {
            let mut round = Md5::new();
            round.update(&digest[..key_bytes]);
            digest = round.finalize();
        }
    }
    digest[..key_bytes].to_vec()
}

fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut output = data.to_vec();
    let Ok(mut cipher) = Rc4::new_from_slice(key) else {
        unreachable!("test keys are always a supported RC4 length")
    };
    cipher.apply_keystream(&mut output);
    output
}

fn user_value(key: &[u8], revision: u8) -> Vec<u8> {
    if revision == 2 {
        return rc4(key, &PADDING);
    }
    let mut hasher = Md5::new();
    hasher.update(PADDING);
    hasher.update(FILE_ID);
    let mut value = rc4(key, &hasher.finalize());
    for round in 1_u8..=19 {
        let rotated: Vec<u8> = key.iter().map(|byte| byte ^ round).collect();
        value = rc4(&rotated, &value);
    }
    value.resize(32, 0);
    value
}

fn object_key(key: &[u8], number: u32, generation: u16) -> Vec<u8> {
    let mut hasher = Md5::new();
    hasher.update(key);
    hasher.update(&number.to_le_bytes()[..3]);
    hasher.update(&generation.to_le_bytes()[..2]);
    let digest = hasher.finalize();
    digest[..(key.len() + 5).min(16)].to_vec()
}

fn escape(bytes: &[u8]) -> String {
    let mut escaped = String::new();
    for byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                escaped.push('\\');
                escaped.push(char::from(*byte));
            }
            _ => escaped.push_str(&format!("\\{byte:03o}")),
        }
    }
    escaped
}

fn build_encrypted_pdf(password: &[u8], revision: u8, key_bytes: usize) -> Vec<u8> {
    let key = file_key(password, revision, key_bytes);
    let content = "BT /F1 12 Tf 20 70 Td (Confidential) Tj ET";
    let encrypted_content = rc4(&object_key(&key, 5, 0), content.as_bytes());
    let title = b"Quarterly Results";
    let encrypted_title = rc4(&object_key(&key, 7, 0), title);
    let version = if revision == 2 { 1 } else { 2 };
    let length = key_bytes * 8;

    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        {
            let mut stream = format!("<< /Length {} >>\nstream\n", encrypted_content.len()).into_bytes();
            stream.extend_from_slice(&encrypted_content);
            stream.extend_from_slice(b"\nendstream");
            stream
        },
        format!(
            "<< /Filter /Standard /V {version} /R {revision} /Length {length} /P {PERMISSIONS} /O ({}) /U ({}) >>",
            escape(&OWNER_VALUE),
            escape(&user_value(&key, revision))
        )
        .into_bytes(),
        format!("<< /Title ({}) >>", escape(&encrypted_title)).into_bytes(),
    ];

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Encrypt 6 0 R /Info 7 0 R /ID [<{}> <{}>] >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1,
            FILE_ID.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            FILE_ID.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn opens_rc4_40_bit_encryption_with_an_empty_user_password()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(build_encrypted_pdf(b"", 2, 5))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Confidential")),
        "decrypted content stream text is missing"
    );
    assert_eq!(
        document.metadata.title.as_deref(),
        Some("Quarterly Results"),
        "decrypted Info strings must reach the IR"
    );
    Ok(())
}

#[test]
fn opens_rc4_128_bit_encryption_with_an_empty_user_password()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(build_encrypted_pdf(b"", 3, 16))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Confidential"))
    );
    Ok(())
}

#[test]
fn opens_a_document_with_a_supplied_user_password() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(build_encrypted_pdf(b"correct horse", 3, 16))?;
    let document = PdfDocument::open_with_password(&source, b"correct horse")?.to_document()?;

    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Confidential"))
    );
    Ok(())
}

#[test]
fn rejects_a_wrong_password_without_guessing() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(build_encrypted_pdf(b"correct horse", 3, 16))?;

    assert!(matches!(
        PdfDocument::open_with_password(&source, b"wrong"),
        Err(DocsightError::EncryptedDocument)
    ));
    assert!(matches!(
        PdfDocument::open(&source),
        Err(DocsightError::EncryptedDocument)
    ));
    Ok(())
}

#[test]
fn reports_an_unknown_security_handler_as_unsupported() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = build_encrypted_pdf(b"", 3, 16);
    let position = bytes
        .windows(16)
        .position(|window| window == b"/Filter /Standard")
        .or_else(|| {
            bytes
                .windows(17)
                .position(|window| window == b"/Filter /Standard")
        })
        .ok_or("standard filter marker missing")?;
    bytes[position + 9..position + 17].copy_from_slice(b"Custom01");

    assert!(matches!(
        PdfDocument::open(&DocumentSource::from_bytes(bytes)?),
        Err(DocsightError::UnsupportedFeature { .. })
            | Err(DocsightError::MalformedDocument { .. })
            | Err(DocsightError::MalformedDocumentAt { .. })
    ));
    Ok(())
}

fn deflate(data: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

fn aes_object_key(key: &[u8], number: u32, generation: u16) -> Vec<u8> {
    let mut hasher = Md5::new();
    hasher.update(key);
    hasher.update(&number.to_le_bytes()[..3]);
    hasher.update(&generation.to_le_bytes()[..2]);
    hasher.update([0x73, 0x41, 0x6C, 0x54]);
    let digest = hasher.finalize();
    digest[..(key.len() + 5).min(16)].to_vec()
}

fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad = 16 - (data.len() % 16);
    let mut padded = data.to_vec();
    padded.extend(std::iter::repeat_n(pad as u8, pad));
    padded
}

fn encrypt_aes128_cbc_blockwise(
    key: &[u8],
    iv: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let cipher = aes::Aes128::new_from_slice(key)?;
    let mut previous = *iv;
    let mut out = Vec::with_capacity(plaintext.len());
    for chunk in plaintext.chunks_exact(16) {
        let mut block = [0_u8; 16];
        for (index, byte) in block.iter_mut().enumerate() {
            *byte = chunk[index] ^ previous[index];
        }
        let mut array = Array::from(block);
        cipher.encrypt_block(&mut array);
        previous.copy_from_slice(&array);
        out.extend_from_slice(&array);
    }
    Ok(out)
}

fn encrypt_aes256_cbc_blockwise(
    key: &[u8],
    iv: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let cipher = aes::Aes256::new_from_slice(key)?;
    let mut previous = *iv;
    let mut out = Vec::with_capacity(plaintext.len());
    for chunk in plaintext.chunks_exact(16) {
        let mut block = [0_u8; 16];
        for (index, byte) in block.iter_mut().enumerate() {
            *byte = chunk[index] ^ previous[index];
        }
        let mut array = Array::from(block);
        cipher.encrypt_block(&mut array);
        previous.copy_from_slice(&array);
        out.extend_from_slice(&array);
    }
    Ok(out)
}

fn encrypt_aes_stream(
    key: &[u8],
    iv: [u8; 16],
    data: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let padded = pkcs7_pad(data);
    let body = match key.len() {
        16 => encrypt_aes128_cbc_blockwise(key, &iv, &padded)?,
        32 => encrypt_aes256_cbc_blockwise(key, &iv, &padded)?,
        other => return Err(format!("unsupported AES key length {other}").into()),
    };
    let mut out = Vec::with_capacity(16 + body.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&body);
    Ok(out)
}

fn r6_hash(
    password: &[u8],
    salt: &[u8],
    extra: &[u8],
) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut hasher = Sha256::new();
    hasher.update(password);
    hasher.update(salt);
    hasher.update(extra);
    let mut digest = hasher.finalize().to_vec();
    for round in 0_usize..287 {
        let mut block = Vec::with_capacity((password.len() + digest.len() + extra.len()) * 64);
        for _ in 0..64 {
            block.extend_from_slice(password);
            block.extend_from_slice(&digest);
            block.extend_from_slice(extra);
        }
        let iv: [u8; 16] = digest[16..32].try_into()?;
        let encrypted = encrypt_aes128_cbc_blockwise(&digest[..16], &iv, &block)?;
        let modulo: u32 = encrypted[..16].iter().map(|byte| u32::from(*byte)).sum();
        digest = match modulo % 3 {
            0 => Sha256::digest(&encrypted).to_vec(),
            1 => Sha384::digest(&encrypted).to_vec(),
            _ => Sha512::digest(&encrypted).to_vec(),
        };
        let last = usize::from(*encrypted.last().ok_or("empty encrypted block")?);
        let rounds = round + 1;
        if rounds >= 64 && last <= rounds - 32 {
            break;
        }
    }
    Ok(digest[..32].try_into()?)
}

fn assemble_objstm_pdf(
    encrypted_objstm: &[u8],
    first: usize,
    member_count: usize,
    encrypted_content: &[u8],
    encrypt_dict: &str,
) -> Vec<u8> {
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let objstm_offset = pdf.len();
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Type /ObjStm /N {member_count} /First {first} /Filter /FlateDecode /Length {} >>\nstream\n",
            encrypted_objstm.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(encrypted_objstm);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    let content_offset = pdf.len();
    pdf.extend_from_slice(
        format!(
            "7 0 obj\n<< /Length {} >>\nstream\n",
            encrypted_content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(encrypted_content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    let encrypt_offset = pdf.len();
    pdf.extend_from_slice(format!("8 0 obj\n{encrypt_dict}\nendobj\n").as_bytes());

    let xref_offset = pdf.len();
    let mut records = Vec::new();
    records.extend_from_slice(&[0, 0, 0, 255]);
    for index in 0..member_count {
        records.extend_from_slice(&[2, 0, 6, index as u8]);
    }
    for offset in [objstm_offset, content_offset, encrypt_offset, xref_offset] {
        records.push(1);
        records.extend_from_slice(&(offset as u16).to_be_bytes());
        records.push(0);
    }
    let id = FILE_ID
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    pdf.extend_from_slice(
        format!(
            "9 0 obj\n<< /Type /XRef /Size 10 /W [1 2 1] /Root 1 0 R /Info 5 0 R /Encrypt 8 0 R /ID [<{id}> <{id}>] /Length {} >>\nstream\n",
            records.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&records);
    pdf.extend_from_slice(
        format!("\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );
    pdf
}

fn objstm_payload() -> Result<(Vec<u8>, usize, usize), Box<dyn std::error::Error>> {
    let members: [(u32, &str); 5] = [
        (1, "<< /Type /Catalog /Pages 2 0 R >>"),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Resources << /Font << /F1 4 0 R >> >> /Contents 7 0 R >>",
        ),
        (4, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"),
        (5, "<< /Title (Annual Catalog Summary) >>"),
    ];
    let mut header = String::new();
    let mut body = String::new();
    for (number, object) in members {
        header.push_str(&format!("{number} {} ", body.len()));
        body.push_str(object);
        body.push('\n');
    }
    let first = header.len();
    let raw = deflate(format!("{header}{body}").as_bytes())?;
    Ok((raw, first, members.len()))
}

fn build_v4_aes128_objstm_pdf(
    password: &[u8],
    cf_length_entry: &str,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let key = file_key(password, 4, 16);
    let (raw_objstm, first, member_count) = objstm_payload()?;
    let encrypted_objstm =
        encrypt_aes_stream(&aes_object_key(&key, 6, 0), [0x12; 16], &raw_objstm)?;
    let content = b"BT /F1 12 Tf 20 70 Td (Catalog report summary) Tj ET";
    let encrypted_content = encrypt_aes_stream(&aes_object_key(&key, 7, 0), [0x34; 16], content)?;
    let encrypt_dict = format!(
        "<< /Filter /Standard /V 4 /R 4 /Length 128 /P {PERMISSIONS} /CF << /StdCF << /CFM /AESV2{cf_length_entry} >> >> /StmF /StdCF /StrF /StdCF /O ({}) /U ({}) >>",
        escape(&OWNER_VALUE),
        escape(&user_value(&key, 4))
    );
    Ok(assemble_objstm_pdf(
        &encrypted_objstm,
        first,
        member_count,
        &encrypted_content,
        &encrypt_dict,
    ))
}

fn build_v5_r6_aes256_objstm_pdf(password: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let file_key = [0x5A_u8; 32];
    let u_val_salt = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
    let u_key_salt = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18];
    let o_val_salt = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28];
    let o_key_salt = [0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38];
    let u_hash = r6_hash(password, &u_val_salt, &[])?;
    let mut user = Vec::with_capacity(48);
    user.extend_from_slice(&u_hash);
    user.extend_from_slice(&u_val_salt);
    user.extend_from_slice(&u_key_salt);
    let ue_key = r6_hash(password, &u_key_salt, &[])?;
    let ue = encrypt_aes256_cbc_blockwise(&ue_key, &[0_u8; 16], &file_key)?;

    let o_hash = r6_hash(b"owner-demo-key", &o_val_salt, &user)?;
    let mut owner = Vec::with_capacity(48);
    owner.extend_from_slice(&o_hash);
    owner.extend_from_slice(&o_val_salt);
    owner.extend_from_slice(&o_key_salt);
    let oe_key = r6_hash(b"owner-demo-key", &o_key_salt, &user)?;
    let oe = encrypt_aes256_cbc_blockwise(&oe_key, &[0_u8; 16], &file_key)?;

    let mut perms_plain = [0xff_u8; 16];
    perms_plain[..4].copy_from_slice(&PERMISSIONS.to_le_bytes());
    perms_plain[4..8].copy_from_slice(&[0xff; 4]);
    perms_plain[8] = b'T';
    perms_plain[9..12].copy_from_slice(b"adb");
    let mut perms_block = Array::from(perms_plain);
    aes::Aes256::new_from_slice(&file_key)?.encrypt_block(&mut perms_block);

    let (raw_objstm, first, member_count) = objstm_payload()?;
    let encrypted_objstm = encrypt_aes_stream(&file_key, [0x45; 16], &raw_objstm)?;
    let content = b"BT /F1 12 Tf 20 70 Td (Catalog report summary) Tj ET";
    let encrypted_content = encrypt_aes_stream(&file_key, [0x67; 16], content)?;
    let encrypt_dict = format!(
        "<< /Filter /Standard /V 5 /R 6 /Length 256 /P {PERMISSIONS} /O ({}) /U ({}) /OE ({}) /UE ({}) /Perms ({}) /CF << /StdCF << /CFM /AESV3 /Length 32 >> >> /StmF /StdCF /StrF /StdCF >>",
        escape(&owner),
        escape(&user),
        escape(&oe),
        escape(&ue),
        escape(&perms_block),
    );
    Ok(assemble_objstm_pdf(
        &encrypted_objstm,
        first,
        member_count,
        &encrypted_content,
        &encrypt_dict,
    ))
}

#[test]
fn opens_rc4_encrypted_object_stream_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/adversarial/encrypted_object_stream.pdf");
    let source = DocumentSource::open(&fixture)?;
    let document = PdfDocument::open_with_password(&source, b"catalog-demo-key")?.to_document()?;
    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Catalog report summary"))
    );
    assert_eq!(
        document.metadata.title.as_deref(),
        Some("Annual Catalog Summary")
    );
    Ok(())
}

#[test]
fn opens_aes128_v4_encrypted_object_stream() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = build_v4_aes128_objstm_pdf(b"catalog-demo-key", " /Length 16")?;
    let source = DocumentSource::from_bytes(bytes)?;
    let document = PdfDocument::open_with_password(&source, b"catalog-demo-key")?.to_document()?;
    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Catalog report summary"))
    );
    assert_eq!(
        document.metadata.title.as_deref(),
        Some("Annual Catalog Summary")
    );
    Ok(())
}

#[test]
fn opens_aes256_r6_encrypted_object_stream() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = build_v5_r6_aes256_objstm_pdf(b"catalog-demo-key")?;
    let source = DocumentSource::from_bytes(bytes)?;
    let document = PdfDocument::open_with_password(&source, b"catalog-demo-key")?.to_document()?;
    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Catalog report summary"))
    );
    assert_eq!(
        document.metadata.title.as_deref(),
        Some("Annual Catalog Summary")
    );
    Ok(())
}

#[test]
fn rejects_v4_aesv2_crypt_filter_with_bit_sized_or_nonpositive_length()
-> Result<(), Box<dyn std::error::Error>> {
    for entry in [" /Length 128", " /Length 0", " /Length -1", " /Length 5"] {
        let bytes = build_v4_aes128_objstm_pdf(b"catalog-demo-key", entry)?;
        let source = DocumentSource::from_bytes(bytes)?;
        assert!(
            matches!(
                PdfDocument::open_with_password(&source, b"catalog-demo-key"),
                Err(DocsightError::MalformedDocument { ref message })
                    if message.contains("crypt filter")
            ),
            "expected crypt filter MalformedDocument for{entry}"
        );
    }
    Ok(())
}

fn r5_hash(password: &[u8], salt: &[u8], extra: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password);
    hasher.update(salt);
    hasher.update(extra);
    hasher.finalize().into()
}

struct V5EncryptSpec<'a> {
    revision: u8,
    user_password: &'a [u8],
    owner_password: &'a [u8],
    encrypt_metadata: bool,
    tamper_perms: bool,
    stream_filter: &'a str,
    string_filter: &'a str,
    eff_filter: Option<&'a str>,
}

fn build_v5_encrypt_dict(
    spec: &V5EncryptSpec<'_>,
    file_key: &[u8; 32],
) -> Result<String, Box<dyn std::error::Error>> {
    let u_val_salt = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
    let u_key_salt = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18];
    let o_val_salt = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28];
    let o_key_salt = [0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38];
    let hash_pw =
        |pw: &[u8], salt: &[u8], extra: &[u8]| -> Result<[u8; 32], Box<dyn std::error::Error>> {
            if spec.revision == 5 {
                Ok(r5_hash(pw, salt, extra))
            } else {
                r6_hash(pw, salt, extra)
            }
        };
    let u_hash = hash_pw(spec.user_password, &u_val_salt, &[])?;
    let mut user = Vec::with_capacity(48);
    user.extend_from_slice(&u_hash);
    user.extend_from_slice(&u_val_salt);
    user.extend_from_slice(&u_key_salt);
    let ue_key = hash_pw(spec.user_password, &u_key_salt, &[])?;
    let ue = encrypt_aes256_cbc_blockwise(&ue_key, &[0_u8; 16], file_key)?;

    let o_hash = hash_pw(spec.owner_password, &o_val_salt, &user)?;
    let mut owner = Vec::with_capacity(48);
    owner.extend_from_slice(&o_hash);
    owner.extend_from_slice(&o_val_salt);
    owner.extend_from_slice(&o_key_salt);
    let oe_key = hash_pw(spec.owner_password, &o_key_salt, &user)?;
    let oe = encrypt_aes256_cbc_blockwise(&oe_key, &[0_u8; 16], file_key)?;

    let mut perms_plain = [0xff_u8; 16];
    perms_plain[..4].copy_from_slice(&PERMISSIONS.to_le_bytes());
    perms_plain[4..8].copy_from_slice(&[0xff; 4]);
    perms_plain[8] = if spec.encrypt_metadata { b'T' } else { b'F' };
    perms_plain[9..12].copy_from_slice(b"adb");
    if spec.tamper_perms {
        perms_plain[10] ^= 0xFF;
    }
    let mut perms_block = Array::from(perms_plain);
    aes::Aes256::new_from_slice(file_key)?.encrypt_block(&mut perms_block);

    let encrypt_meta_entry = if spec.encrypt_metadata {
        ""
    } else {
        " /EncryptMetadata false"
    };
    let eff_entry = match spec.eff_filter {
        Some(name) => format!(" /EFF /{name}"),
        None => String::new(),
    };
    Ok(format!(
        "<< /Filter /Standard /V 5 /R {} /Length 256 /P {PERMISSIONS}{encrypt_meta_entry} /O ({}) /U ({}) /OE ({}) /UE ({}) /Perms ({}) /CF << /StdCF << /CFM /AESV3 /Length 32 >> /PlainCF << /CFM /None /Length 32 >> >> /StmF /{} /StrF /{}{} >>",
        spec.revision,
        escape(&owner),
        escape(&user),
        escape(&oe),
        escape(&ue),
        escape(&perms_block),
        spec.stream_filter,
        spec.string_filter,
        eff_entry,
    ))
}

fn assemble_classic_pdf(
    objects: &[Vec<u8>],
    encrypt_obj_num: usize,
    info_obj_num: usize,
) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    let id = FILE_ID
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Encrypt {encrypt_obj_num} 0 R /Info {info_obj_num} 0 R /ID [<{id}> <{id}>] >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn opens_aes256_r5_raw_utf8_and_r6_with_saslprep_normalized_user_and_owner_passwords()
-> Result<(), Box<dyn std::error::Error>> {
    let file_key = [0x6B_u8; 32];
    let r6_normalized_user = "caf\u{00E9} IX";
    let r6_normalized_owner = "owner key";
    let r5_raw_user = "cafe\u{0301}\u{00A0}\u{2168}\u{00AD}";
    let r5_raw_owner = "owner\u{1680}key\u{200B}";
    for revision in [5_u8, 6_u8] {
        let (stored_user, stored_owner) = if revision == 6 {
            (
                r6_normalized_user.as_bytes(),
                r6_normalized_owner.as_bytes(),
            )
        } else {
            (r5_raw_user.as_bytes(), r5_raw_owner.as_bytes())
        };
        let encrypt_dict = build_v5_encrypt_dict(
            &V5EncryptSpec {
                revision,
                user_password: stored_user,
                owner_password: stored_owner,
                encrypt_metadata: true,
                tamper_perms: false,
                stream_filter: "StdCF",
                string_filter: "StdCF",
                eff_filter: None,
            },
            &file_key,
        )?;
        let content = b"BT /F1 12 Tf 20 70 Td (Unicode Password Verified) Tj ET";
        let encrypted_content = encrypt_aes_stream(&file_key, [0x22; 16], content)?;
        let encrypted_title = encrypt_aes_stream(&file_key, [0x33; 16], b"Encrypted Summary")?;
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            {
                let mut s = format!("<< /Length {} >>\nstream\n", encrypted_content.len()).into_bytes();
                s.extend_from_slice(&encrypted_content);
                s.extend_from_slice(b"\nendstream");
                s
            },
            encrypt_dict.into_bytes(),
            format!("<< /Title ({}) >>", escape(&encrypted_title)).into_bytes(),
        ];
        let pdf = assemble_classic_pdf(&objects, 6, 7);
        let source = DocumentSource::from_bytes(pdf)?;

        let doc_user =
            PdfDocument::open_with_password(&source, r5_raw_user.as_bytes())?.to_document()?;
        assert!(
            doc_user
                .blocks
                .iter()
                .any(|block| block.text().contains("Unicode Password Verified"))
        );
        assert_eq!(
            doc_user.metadata.title.as_deref(),
            Some("Encrypted Summary")
        );

        let doc_owner =
            PdfDocument::open_with_password(&source, r5_raw_owner.as_bytes())?.to_document()?;
        assert!(
            doc_owner
                .blocks
                .iter()
                .any(|block| block.text().contains("Unicode Password Verified"))
        );

        assert!(matches!(
            PdfDocument::open_with_password(&source, "cafe\u{0301}\u{0007}".as_bytes()),
            Err(DocsightError::EncryptedDocument)
        ));
    }
    Ok(())
}

#[test]
fn rejects_aes256_pdf_with_tampered_perms_entry() -> Result<(), Box<dyn std::error::Error>> {
    let file_key = [0x44_u8; 32];
    let encrypt_dict = build_v5_encrypt_dict(
        &V5EncryptSpec {
            revision: 6,
            user_password: b"valid-user",
            owner_password: b"valid-owner",
            encrypt_metadata: true,
            tamper_perms: true,
            stream_filter: "StdCF",
            string_filter: "StdCF",
            eff_filter: None,
        },
        &file_key,
    )?;
    let content = b"BT /F1 12 Tf 20 70 Td (Tampered) Tj ET";
    let encrypted_content = encrypt_aes_stream(&file_key, [0x22; 16], content)?;
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        {
            let mut s = format!("<< /Length {} >>\nstream\n", encrypted_content.len()).into_bytes();
            s.extend_from_slice(&encrypted_content);
            s.extend_from_slice(b"\nendstream");
            s
        },
        encrypt_dict.into_bytes(),
        b"<< >>".to_vec(),
    ];
    let source = DocumentSource::from_bytes(assemble_classic_pdf(&objects, 6, 7))?;
    assert!(matches!(
        PdfDocument::open_with_password(&source, b"valid-user"),
        Err(DocsightError::MalformedDocument { ref message }) if message.contains("Perms")
    ));
    Ok(())
}

#[test]
fn honors_aes256_encrypt_metadata_false_and_per_object_crypt_overrides()
-> Result<(), Box<dyn std::error::Error>> {
    let file_key = [0x77_u8; 32];
    let encrypt_dict = build_v5_encrypt_dict(
        &V5EncryptSpec {
            revision: 6,
            user_password: b"meta-pass",
            owner_password: b"meta-owner",
            encrypt_metadata: false,
            tamper_perms: false,
            stream_filter: "StdCF",
            string_filter: "Identity",
            eff_filter: Some("PlainCF"),
        },
        &file_key,
    )?;
    let plain_xmp = concat!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">",
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">",
        "<rdf:Description xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:pdf=\"http://ns.adobe.com/pdf/1.3/\">",
        "<pdf:Producer>DocSight Test Producer</pdf:Producer>",
        "</rdf:Description></rdf:RDF></x:xmpmeta>"
    )
    .as_bytes();
    let plain_content_compressed = deflate(b"BT /F1 12 Tf 20 70 Td (Crypt Identity Stream) Tj ET")?;
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Metadata 8 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        {
            let mut s = format!(
                "<< /Filter [/Crypt /FlateDecode] /DecodeParms [<< /Type /CryptFilterDecodeParms /Name /Identity >> null] /Length {} >>\nstream\n",
                plain_content_compressed.len()
            )
            .into_bytes();
            s.extend_from_slice(&plain_content_compressed);
            s.extend_from_slice(b"\nendstream");
            s
        },
        encrypt_dict.into_bytes(),
        b"<< /Title (Plain String With StrF Identity) >>".to_vec(),
        {
            let mut s = format!(
                "<< /Type /Metadata /Subtype /XML /Length {} >>\nstream\n",
                plain_xmp.len()
            )
            .into_bytes();
            s.extend_from_slice(plain_xmp);
            s.extend_from_slice(b"\nendstream");
            s
        },
    ];
    let source = DocumentSource::from_bytes(assemble_classic_pdf(&objects, 6, 7))?;
    let doc = PdfDocument::open_with_password(&source, b"meta-pass")?.to_document()?;
    assert!(
        doc.blocks
            .iter()
            .any(|block| block.text().contains("Crypt Identity Stream"))
    );
    assert_eq!(
        doc.metadata.title.as_deref(),
        Some("Plain String With StrF Identity")
    );
    assert_eq!(
        doc.xmp_metadata
            .as_ref()
            .and_then(|xmp| xmp.producer.as_deref()),
        Some("DocSight Test Producer")
    );
    Ok(())
}

#[test]
fn honors_aes256_named_crypt_override_on_objstm_and_rejects_non_first_crypt_filter()
-> Result<(), Box<dyn std::error::Error>> {
    let file_key = [0x88_u8; 32];
    let encrypt_dict = build_v5_encrypt_dict(
        &V5EncryptSpec {
            revision: 6,
            user_password: b"override-pass",
            owner_password: b"override-owner",
            encrypt_metadata: true,
            tamper_perms: false,
            stream_filter: "Identity",
            string_filter: "StdCF",
            eff_filter: None,
        },
        &file_key,
    )?;
    let (raw_objstm, first, member_count) = objstm_payload()?;
    let encrypted_objstm = encrypt_aes_stream(&file_key, [0x91; 16], &raw_objstm)?;
    let plain_content = b"BT /F1 12 Tf 20 70 Td (Named Crypt ObjStm) Tj ET";

    let mut pdf = b"%PDF-1.7\n".to_vec();
    let objstm_offset = pdf.len();
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Type /ObjStm /N {member_count} /First {first} /Filter [/Crypt /FlateDecode] /DecodeParms [<< /Name /StdCF >> null] /Length {} >>\nstream\n",
            encrypted_objstm.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&encrypted_objstm);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    let content_offset = pdf.len();
    pdf.extend_from_slice(
        format!("7 0 obj\n<< /Length {} >>\nstream\n", plain_content.len()).as_bytes(),
    );
    pdf.extend_from_slice(plain_content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    let encrypt_offset = pdf.len();
    pdf.extend_from_slice(format!("8 0 obj\n{encrypt_dict}\nendobj\n").as_bytes());

    let xref_offset = pdf.len();
    let mut records = Vec::new();
    records.extend_from_slice(&[0, 0, 0, 255]);
    for index in 0..member_count {
        records.extend_from_slice(&[2, 0, 6, index as u8]);
    }
    for offset in [objstm_offset, content_offset, encrypt_offset, xref_offset] {
        records.push(1);
        records.extend_from_slice(&(offset as u16).to_be_bytes());
        records.push(0);
    }
    let id = FILE_ID
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    pdf.extend_from_slice(
        format!(
            "9 0 obj\n<< /Type /XRef /Size 10 /W [1 2 1] /Root 1 0 R /Info 5 0 R /Encrypt 8 0 R /ID [<{id}> <{id}>] /Length {} >>\nstream\n",
            records.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&records);
    pdf.extend_from_slice(
        format!("\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );

    let source = DocumentSource::from_bytes(pdf)?;
    let doc = PdfDocument::open_with_password(&source, b"override-pass")?.to_document()?;
    assert!(
        doc.blocks
            .iter()
            .any(|block| block.text().contains("Named Crypt ObjStm"))
    );
    assert_eq!(
        doc.metadata.title.as_deref(),
        Some("Annual Catalog Summary")
    );

    let bad_stream_body = deflate(b"BT /F1 12 Tf 20 70 Td (Bad Order) Tj ET")?;
    let bad_objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        {
            let mut s = format!(
                "<< /Filter [/FlateDecode /Crypt] /DecodeParms [null << /Name /Identity >>] /Length {} >>\nstream\n",
                bad_stream_body.len()
            )
            .into_bytes();
            s.extend_from_slice(&bad_stream_body);
            s.extend_from_slice(b"\nendstream");
            s
        },
        encrypt_dict.into_bytes(),
        b"<< >>".to_vec(),
    ];
    let bad_source = DocumentSource::from_bytes(assemble_classic_pdf(&bad_objects, 6, 7))?;
    assert!(matches!(
        PdfDocument::open_with_password(&bad_source, b"override-pass")?.to_document(),
        Err(DocsightError::MalformedDocument { ref message }) if message.contains("Crypt")
    ));
    Ok(())
}
