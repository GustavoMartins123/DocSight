use docsight_core::{DEFAULT_IO_WINDOW_BYTES, DocsightError};
use sha2::{Digest, Sha256};
#[cfg(not(unix))]
use std::collections::hash_map::RandomState;
use std::fmt;
#[cfg(not(unix))]
use std::hash::BuildHasher;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
#[cfg(not(unix))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{Ordering, compiler_fence};
#[cfg(not(unix))]
use std::time::{SystemTime, UNIX_EPOCH};

pub const KEY_LEN: usize = 32;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 200_000;
pub const ENCRYPTION_META_MAGIC: [u8; 4] = *b"DSCK";
pub const ENCRYPTION_META_VERSION: u32 = 1;
pub const ENCRYPTION_KDF_ID: &str = "pbkdf2-hmac-sha256";
pub const ENCRYPTED_ENVELOPE_MAGIC: [u8; 4] = *b"DSCE";
pub const ENCRYPTED_ENVELOPE_VERSION: u32 = 1;
pub const CIPHER_CHACHA20_POLY1305: u8 = 1;
pub const ENCRYPTED_HEADER_BYTES: usize = 4 + 4 + 1 + 1 + 32 + SALT_LEN + 8;

const KEY_CHECK_DOMAIN: &[u8] = b"docsight-cache-key-check-v1";
const ENTRY_KEY_DOMAIN: &[u8] = b"docsight-cache-entry-key-v1";
const ENTRY_NONCE_DOMAIN: &[u8] = b"docsight-cache-entry-nonce-v1";
const PDF_PASSWORD_BINDING_DOMAIN: &[u8] = b"docsight-pdf-password-binding-v1";
const CHACHA20_CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];
const HMAC_BLOCK_LEN: usize = 64;

#[cfg(not(unix))]
static SALT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum EnvelopePurpose {
    IrEntry = 1,
    SearchSidecar = 2,
    SpatialSidecar = 3,
    ArtifactEntry = 4,
}

impl EnvelopePurpose {
    pub(crate) fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::IrEntry),
            2 => Some(Self::SearchSidecar),
            3 => Some(Self::SpatialSidecar),
            4 => Some(Self::ArtifactEntry),
            _ => None,
        }
    }
}

pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl PartialEq for SecretBytes {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.0, &other.0)
    }
}

impl Eq for SecretBytes {}

impl Clone for SecretBytes {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretBytes([REDACTED])")
    }
}

pub struct SecretKey([u8; KEY_LEN]);

impl SecretKey {
    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    pub(crate) fn key_check_tag(&self) -> [u8; KEY_LEN] {
        hmac_sha256(&self.0, KEY_CHECK_DOMAIN)
    }

    pub(crate) fn password_binding(&self, role: &[u8], password: &[u8]) -> [u8; KEY_LEN] {
        let mut msg = Vec::with_capacity(
            PDF_PASSWORD_BINDING_DOMAIN.len() + 1 + 4 + role.len() + 8 + password.len(),
        );
        msg.extend_from_slice(PDF_PASSWORD_BINDING_DOMAIN);
        msg.push(0);
        msg.extend_from_slice(&(role.len() as u32).to_be_bytes());
        msg.extend_from_slice(role);
        msg.extend_from_slice(&(password.len() as u64).to_be_bytes());
        msg.extend_from_slice(password);
        let tag = hmac_sha256(&self.0, &msg);
        zeroize_slice(&mut msg);
        tag
    }
}

impl Clone for SecretKey {
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretKey([REDACTED])")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EncryptionMeta {
    pub(crate) iterations: u32,
    pub(crate) salt: [u8; SALT_LEN],
    pub(crate) key_check: [u8; KEY_LEN],
}

impl EncryptionMeta {
    pub(crate) fn create(
        passphrase: &[u8],
        iterations: u32,
    ) -> Result<(Self, SecretKey), DocsightError> {
        if iterations == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "cache KDF iteration count must be greater than zero".to_owned(),
            });
        }
        let salt = generate_salt()?;
        let master_key = derive_master_key(passphrase, &salt, iterations)?;
        let key_check = master_key.key_check_tag();
        Ok((
            Self {
                iterations,
                salt,
                key_check,
            },
            master_key,
        ))
    }

    pub(crate) fn verify(&self, passphrase: &[u8]) -> Result<SecretKey, DocsightError> {
        let master_key = derive_master_key(passphrase, &self.salt, self.iterations)?;
        let expected = master_key.key_check_tag();
        if !constant_time_eq(&expected, &self.key_check) {
            return Err(DocsightError::VerificationFailed {
                message: "cache encryption key does not match the encrypted cache directory"
                    .to_owned(),
            });
        }
        Ok(master_key)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, DocsightError> {
        let kdf_bytes = ENCRYPTION_KDF_ID.as_bytes();
        let kdf_len =
            u16::try_from(kdf_bytes.len()).map_err(|_| DocsightError::BackendFailure {
                backend: "docsight-cache".to_owned(),
                message: "cache KDF identifier exceeds u16".to_owned(),
            })?;
        let mut out = Vec::with_capacity(4 + 4 + 2 + kdf_bytes.len() + 4 + SALT_LEN + KEY_LEN);
        out.extend_from_slice(&ENCRYPTION_META_MAGIC);
        out.extend_from_slice(&ENCRYPTION_META_VERSION.to_be_bytes());
        out.extend_from_slice(&kdf_len.to_be_bytes());
        out.extend_from_slice(kdf_bytes);
        out.extend_from_slice(&self.iterations.to_be_bytes());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.key_check);
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, DocsightError> {
        let invalid = || DocsightError::VerificationFailed {
            message: "encrypted cache metadata is invalid or corrupt".to_owned(),
        };
        if bytes.len() < 10 {
            return Err(invalid());
        }
        if bytes[..4] != ENCRYPTION_META_MAGIC {
            return Err(invalid());
        }
        let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != ENCRYPTION_META_VERSION {
            return Err(invalid());
        }
        let kdf_len = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
        let kdf_end = 10_usize.checked_add(kdf_len).ok_or_else(invalid)?;
        let expected_len = kdf_end
            .checked_add(4 + SALT_LEN + KEY_LEN)
            .ok_or_else(invalid)?;
        if bytes.len() != expected_len {
            return Err(invalid());
        }
        if &bytes[10..kdf_end] != ENCRYPTION_KDF_ID.as_bytes() {
            return Err(invalid());
        }
        let iterations = u32::from_be_bytes([
            bytes[kdf_end],
            bytes[kdf_end + 1],
            bytes[kdf_end + 2],
            bytes[kdf_end + 3],
        ]);
        if iterations == 0 {
            return Err(invalid());
        }
        let salt_start = kdf_end + 4;
        let check_start = salt_start + SALT_LEN;
        let mut salt = [0_u8; SALT_LEN];
        salt.copy_from_slice(&bytes[salt_start..check_start]);
        let mut key_check = [0_u8; KEY_LEN];
        key_check.copy_from_slice(&bytes[check_start..check_start + KEY_LEN]);
        Ok(Self {
            iterations,
            salt,
            key_check,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EnvelopeHeader {
    pub(crate) purpose: EnvelopePurpose,
    pub(crate) key_digest: [u8; 32],
    pub(crate) entry_salt: [u8; SALT_LEN],
    pub(crate) ciphertext_len: u64,
}

impl EnvelopeHeader {
    pub(crate) fn encode(&self) -> [u8; ENCRYPTED_HEADER_BYTES] {
        let mut out = [0_u8; ENCRYPTED_HEADER_BYTES];
        out[0..4].copy_from_slice(&ENCRYPTED_ENVELOPE_MAGIC);
        out[4..8].copy_from_slice(&ENCRYPTED_ENVELOPE_VERSION.to_be_bytes());
        out[8] = CIPHER_CHACHA20_POLY1305;
        out[9] = self.purpose as u8;
        out[10..42].copy_from_slice(&self.key_digest);
        out[42..58].copy_from_slice(&self.entry_salt);
        out[58..66].copy_from_slice(&self.ciphertext_len.to_be_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8; ENCRYPTED_HEADER_BYTES]) -> Option<Self> {
        if bytes[0..4] != ENCRYPTED_ENVELOPE_MAGIC {
            return None;
        }
        let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != ENCRYPTED_ENVELOPE_VERSION || bytes[8] != CIPHER_CHACHA20_POLY1305 {
            return None;
        }
        let purpose = EnvelopePurpose::from_byte(bytes[9])?;
        let mut key_digest = [0_u8; 32];
        key_digest.copy_from_slice(&bytes[10..42]);
        let mut entry_salt = [0_u8; SALT_LEN];
        entry_salt.copy_from_slice(&bytes[42..58]);
        let ciphertext_len = u64::from_be_bytes([
            bytes[58], bytes[59], bytes[60], bytes[61], bytes[62], bytes[63], bytes[64], bytes[65],
        ]);
        Some(Self {
            purpose,
            key_digest,
            entry_salt,
            ciphertext_len,
        })
    }
}

pub(crate) fn derive_master_key(
    passphrase: &[u8],
    salt: &[u8; SALT_LEN],
    iterations: u32,
) -> Result<SecretKey, DocsightError> {
    let mut raw = [0_u8; KEY_LEN];
    pbkdf2_hmac_sha256(passphrase, salt, iterations, &mut raw)?;
    Ok(SecretKey::from_bytes(raw))
}

fn derive_entry_key_and_nonce(
    master_key: &SecretKey,
    header_bytes: &[u8; ENCRYPTED_HEADER_BYTES],
) -> (SecretKey, [u8; NONCE_LEN]) {
    let mut key_input = Vec::with_capacity(ENTRY_KEY_DOMAIN.len() + 1 + 4 + header_bytes.len());
    key_input.extend_from_slice(ENTRY_KEY_DOMAIN);
    key_input.push(0);
    key_input.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    key_input.extend_from_slice(header_bytes);
    let key_raw = hmac_sha256(master_key.as_bytes(), &key_input);
    zeroize_slice(&mut key_input);

    let mut nonce_input = Vec::with_capacity(ENTRY_NONCE_DOMAIN.len() + 1 + 4 + header_bytes.len());
    nonce_input.extend_from_slice(ENTRY_NONCE_DOMAIN);
    nonce_input.push(0);
    nonce_input.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    nonce_input.extend_from_slice(header_bytes);
    let mut nonce_raw = hmac_sha256(master_key.as_bytes(), &nonce_input);
    zeroize_slice(&mut nonce_input);
    let mut nonce = [0_u8; NONCE_LEN];
    nonce.copy_from_slice(&nonce_raw[..NONCE_LEN]);
    zeroize_slice(&mut nonce_raw);
    (SecretKey::from_bytes(key_raw), nonce)
}

pub(crate) fn seal_envelope_stream<R: Read, W: Write>(
    master_key: &SecretKey,
    purpose: EnvelopePurpose,
    key_digest: [u8; 32],
    reader: &mut R,
    plaintext_len: u64,
    writer: &mut W,
) -> Result<u64, DocsightError> {
    let entry_salt = generate_salt()?;
    let header = EnvelopeHeader {
        purpose,
        key_digest,
        entry_salt,
        ciphertext_len: plaintext_len,
    };
    let header_bytes = header.encode();
    let (entry_key, nonce) = derive_entry_key_and_nonce(master_key, &header_bytes);
    let mut poly_key = poly1305_key_gen(entry_key.as_bytes(), &nonce);
    let mut mac = Poly1305::new(&poly_key);
    zeroize_slice(&mut poly_key);
    mac.update_padded(&header_bytes);

    let mut cipher = ChaCha20Stream::new(entry_key.as_bytes(), 1, &nonce);
    writer
        .write_all(&header_bytes)
        .map_err(stream_io_error("encrypted cache header"))?;
    let mut buffer = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    let mut processed = 0_u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(stream_io_error("cache encryption input"))?;
        if read == 0 {
            break;
        }
        processed =
            processed
                .checked_add(read as u64)
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-cache".to_owned(),
                    message: "encrypted entry length overflow".to_owned(),
                })?;
        if processed > plaintext_len {
            return Err(DocsightError::BackendFailure {
                backend: "docsight-cache".to_owned(),
                message: "cache encryption input exceeded declared length".to_owned(),
            });
        }
        cipher.apply(&mut buffer[..read])?;
        mac.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(stream_io_error("encrypted cache payload"))?;
    }
    if processed != plaintext_len {
        return Err(DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: "cache encryption input was shorter than declared length".to_owned(),
        });
    }
    mac.pad_current_block();
    let mut lengths = [0_u8; 16];
    lengths[..8].copy_from_slice(&(header_bytes.len() as u64).to_le_bytes());
    lengths[8..].copy_from_slice(&processed.to_le_bytes());
    mac.update(&lengths);
    let tag = mac.finalize();
    writer
        .write_all(&tag)
        .map_err(stream_io_error("encrypted cache tag"))?;
    (ENCRYPTED_HEADER_BYTES as u64)
        .checked_add(processed)
        .and_then(|value| value.checked_add(TAG_LEN as u64))
        .ok_or_else(|| DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: "encrypted entry total length overflow".to_owned(),
        })
}

pub(crate) fn open_envelope_stream_to_tempfile<R: Read>(
    master_key: &SecretKey,
    expected_purpose: EnvelopePurpose,
    expected_key_digest: Option<[u8; 32]>,
    reader: &mut R,
    temp_dir: &Path,
) -> Result<(EnvelopeHeader, std::fs::File), DocsightError> {
    let auth_err = || DocsightError::VerificationFailed {
        message: "encrypted cache entry failed authentication".to_owned(),
    };
    let mut header_bytes = [0_u8; ENCRYPTED_HEADER_BYTES];
    read_exact_or_err(reader, &mut header_bytes, auth_err)?;
    let header = EnvelopeHeader::decode(&header_bytes).ok_or_else(auth_err)?;
    if header.purpose != expected_purpose {
        return Err(auth_err());
    }
    if let Some(expected_digest) = expected_key_digest
        && !constant_time_eq(&header.key_digest, &expected_digest)
    {
        return Err(auth_err());
    }
    let (entry_key, nonce) = derive_entry_key_and_nonce(master_key, &header_bytes);
    let mut poly_key = poly1305_key_gen(entry_key.as_bytes(), &nonce);
    let mut mac = Poly1305::new(&poly_key);
    zeroize_slice(&mut poly_key);
    mac.update_padded(&header_bytes);

    let mut plain_file = tempfile::tempfile_in(temp_dir).map_err(|source| DocsightError::Io {
        path: temp_dir.to_path_buf(),
        source,
    })?;
    let mut cipher = ChaCha20Stream::new(entry_key.as_bytes(), 1, &nonce);
    let mut remaining = header.ciphertext_len;
    let mut buffer = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    let outcome = (|| -> Result<(), DocsightError> {
        while remaining > 0 {
            let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
            read_exact_or_err(reader, &mut buffer[..want], auth_err)?;
            mac.update(&buffer[..want]);
            cipher.apply(&mut buffer[..want])?;
            plain_file
                .write_all(&buffer[..want])
                .map_err(stream_io_error("decrypted cache output"))?;
            remaining -= want as u64;
        }
        mac.pad_current_block();
        let mut lengths = [0_u8; 16];
        lengths[..8].copy_from_slice(&(header_bytes.len() as u64).to_le_bytes());
        lengths[8..].copy_from_slice(&header.ciphertext_len.to_le_bytes());
        mac.update(&lengths);
        let computed_tag = mac.finalize();

        let mut stored_tag = [0_u8; TAG_LEN];
        read_exact_or_err(reader, &mut stored_tag, auth_err)?;
        let mut extra = [0_u8; 1];
        if reader.read(&mut extra).map_err(|_| auth_err())? != 0 {
            return Err(auth_err());
        }
        if !constant_time_eq(&computed_tag, &stored_tag) {
            return Err(auth_err());
        }
        plain_file
            .flush()
            .map_err(stream_io_error("decrypted cache output"))?;
        plain_file
            .seek(SeekFrom::Start(0))
            .map_err(stream_io_error("decrypted cache seek"))?;
        Ok(())
    })();
    zeroize_slice(&mut buffer);
    outcome?;
    Ok((header, plain_file))
}

fn read_exact_or_err<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    on_err: impl Fn() -> DocsightError,
) -> Result<(), DocsightError> {
    let mut filled = 0_usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Err(on_err()),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(on_err()),
        }
    }
    Ok(())
}

fn stream_io_error(context: &'static str) -> impl FnOnce(io::Error) -> DocsightError {
    move |source| DocsightError::Io {
        path: std::path::PathBuf::from(format!("<{context}>")),
        source,
    }
}

pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub fn zeroize_slice(slice: &mut [u8]) {
    slice.fill(0);
    std::hint::black_box(&mut *slice);
    compiler_fence(Ordering::SeqCst);
}

#[cfg(unix)]
pub(crate) fn generate_salt() -> Result<[u8; SALT_LEN], DocsightError> {
    let mut salt = [0_u8; SALT_LEN];
    let mut file = std::fs::File::open("/dev/urandom").map_err(|source| DocsightError::Io {
        path: std::path::PathBuf::from("/dev/urandom"),
        source,
    })?;
    file.read_exact(&mut salt)
        .map_err(|source| DocsightError::Io {
            path: std::path::PathBuf::from("/dev/urandom"),
            source,
        })?;
    Ok(salt)
}

#[cfg(not(unix))]
pub(crate) fn generate_salt() -> Result<[u8; SALT_LEN], DocsightError> {
    let mut hasher = Sha256::new();
    let seq = SALT_COUNTER.fetch_add(1, Ordering::Relaxed);
    hasher.update(b"docsight-cache-salt-v1");
    hasher.update(seq.to_be_bytes());
    hasher.update(std::process::id().to_be_bytes());
    if let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(duration.as_nanos().to_be_bytes());
    }
    for index in 0_u64..8 {
        let state = RandomState::new();
        hasher.update(state.hash_one((index, seq)).to_be_bytes());
    }
    let digest = hasher.finalize();
    let mut salt = [0_u8; SALT_LEN];
    salt.copy_from_slice(&digest[..SALT_LEN]);
    Ok(salt)
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; KEY_LEN] {
    let (inner, outer) = hmac_keyed_states(key);
    hmac_sha256_from_states(&inner, &outer, message)
}

fn hmac_keyed_states(key: &[u8]) -> (Sha256, Sha256) {
    let mut key_block = [0_u8; HMAC_BLOCK_LEN];
    if key.len() > HMAC_BLOCK_LEN {
        let hashed = Sha256::digest(key);
        key_block[..KEY_LEN].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36_u8; HMAC_BLOCK_LEN];
    let mut opad = [0x5c_u8; HMAC_BLOCK_LEN];
    for i in 0..HMAC_BLOCK_LEN {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    let mut outer = Sha256::new();
    outer.update(opad);
    zeroize_slice(&mut key_block);
    zeroize_slice(&mut ipad);
    zeroize_slice(&mut opad);
    (inner, outer)
}

fn hmac_sha256_from_states(
    inner_base: &Sha256,
    outer_base: &Sha256,
    message: &[u8],
) -> [u8; KEY_LEN] {
    let mut inner = inner_base.clone();
    inner.update(message);
    let mut inner_hash: [u8; KEY_LEN] = inner.finalize().into();
    let mut outer = outer_base.clone();
    outer.update(inner_hash);
    zeroize_slice(&mut inner_hash);
    outer.finalize().into()
}

pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<(), DocsightError> {
    if iterations == 0 {
        return Err(DocsightError::InvalidArgument {
            message: "PBKDF2 iteration count must be greater than zero".to_owned(),
        });
    }
    if out.is_empty() {
        return Ok(());
    }
    let (inner_base, outer_base) = hmac_keyed_states(password);
    let blocks = out.len().div_ceil(KEY_LEN);
    let mut salt_and_index = Vec::with_capacity(salt.len() + 4);
    salt_and_index.extend_from_slice(salt);
    for block_idx in 1..=blocks {
        let index = u32::try_from(block_idx).map_err(|_| DocsightError::InvalidArgument {
            message: "PBKDF2 derived key length overflow".to_owned(),
        })?;
        salt_and_index.truncate(salt.len());
        salt_and_index.extend_from_slice(&index.to_be_bytes());
        let mut u = hmac_sha256_from_states(&inner_base, &outer_base, &salt_and_index);
        let mut t = u;
        for _ in 1..iterations {
            u = hmac_sha256_from_states(&inner_base, &outer_base, &u);
            for (dst, src) in t.iter_mut().zip(u.iter()) {
                *dst ^= *src;
            }
        }
        let start = (block_idx - 1) * KEY_LEN;
        let take = (out.len() - start).min(KEY_LEN);
        out[start..start + take].copy_from_slice(&t[..take]);
        zeroize_slice(&mut u);
        zeroize_slice(&mut t);
    }
    Ok(())
}

fn load_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

pub fn chacha20_block(key: &[u8; KEY_LEN], counter: u32, nonce: &[u8; NONCE_LEN]) -> [u8; 64] {
    let initial = [
        CHACHA20_CONSTANTS[0],
        CHACHA20_CONSTANTS[1],
        CHACHA20_CONSTANTS[2],
        CHACHA20_CONSTANTS[3],
        load_u32_le(key, 0),
        load_u32_le(key, 4),
        load_u32_le(key, 8),
        load_u32_le(key, 12),
        load_u32_le(key, 16),
        load_u32_le(key, 20),
        load_u32_le(key, 24),
        load_u32_le(key, 28),
        counter,
        load_u32_le(nonce, 0),
        load_u32_le(nonce, 4),
        load_u32_le(nonce, 8),
    ];
    let mut state = initial;
    for _ in 0..10 {
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }
    let mut out = [0_u8; 64];
    for i in 0..16 {
        let word = state[i].wrapping_add(initial[i]).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&word);
    }
    out
}

pub struct ChaCha20Stream {
    key: SecretKey,
    nonce: [u8; NONCE_LEN],
    counter: u32,
    exhausted: bool,
    block: [u8; 64],
    pos: usize,
}

impl ChaCha20Stream {
    pub fn new(key: &[u8; KEY_LEN], initial_counter: u32, nonce: &[u8; NONCE_LEN]) -> Self {
        Self {
            key: SecretKey::from_bytes(*key),
            nonce: *nonce,
            counter: initial_counter,
            exhausted: false,
            block: [0_u8; 64],
            pos: 64,
        }
    }

    pub fn apply(&mut self, data: &mut [u8]) -> Result<(), DocsightError> {
        let mut idx = 0_usize;
        while idx < data.len() {
            if self.pos == 64 {
                if self.exhausted {
                    return Err(DocsightError::BackendFailure {
                        backend: "docsight-cache".to_owned(),
                        message: "ChaCha20 block counter exhausted".to_owned(),
                    });
                }
                self.block = chacha20_block(self.key.as_bytes(), self.counter, &self.nonce);
                self.pos = 0;
                match self.counter.checked_add(1) {
                    Some(next) => self.counter = next,
                    None => self.exhausted = true,
                }
            }
            let avail = 64 - self.pos;
            let take = avail.min(data.len() - idx);
            for i in 0..take {
                data[idx + i] ^= self.block[self.pos + i];
            }
            self.pos += take;
            idx += take;
        }
        Ok(())
    }
}

impl Drop for ChaCha20Stream {
    fn drop(&mut self) {
        zeroize_slice(&mut self.block);
        zeroize_slice(&mut self.nonce);
    }
}

pub fn poly1305_key_gen(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN]) -> [u8; KEY_LEN] {
    let mut block = chacha20_block(key, 0, nonce);
    let mut out = [0_u8; KEY_LEN];
    out.copy_from_slice(&block[..KEY_LEN]);
    zeroize_slice(&mut block);
    out
}

pub struct Poly1305 {
    r: [u64; 5],
    s_r: [u64; 4],
    pad: [u32; 4],
    h: [u64; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    pub fn new(one_time_key: &[u8; KEY_LEN]) -> Self {
        let mut r_bytes = [0_u8; 16];
        r_bytes.copy_from_slice(&one_time_key[..16]);
        r_bytes[3] &= 15;
        r_bytes[7] &= 15;
        r_bytes[11] &= 15;
        r_bytes[15] &= 15;
        r_bytes[4] &= 252;
        r_bytes[8] &= 252;
        r_bytes[12] &= 252;

        let r0 = u64::from(load_u32_le(&r_bytes, 0) & 0x3ff_ffff);
        let r1 = u64::from((load_u32_le(&r_bytes, 3) >> 2) & 0x3ff_ffff);
        let r2 = u64::from((load_u32_le(&r_bytes, 6) >> 4) & 0x3ff_ffff);
        let r3 = u64::from((load_u32_le(&r_bytes, 9) >> 6) & 0x3ff_ffff);
        let r4 = u64::from((load_u32_le(&r_bytes, 12) >> 8) & 0x3ff_ffff);
        zeroize_slice(&mut r_bytes);

        let pad = [
            load_u32_le(one_time_key, 16),
            load_u32_le(one_time_key, 20),
            load_u32_le(one_time_key, 24),
            load_u32_le(one_time_key, 28),
        ];
        Self {
            r: [r0, r1, r2, r3, r4],
            s_r: [r1 * 5, r2 * 5, r3 * 5, r4 * 5],
            pad,
            h: [0_u64; 5],
            buf: [0_u8; 16],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let need = 16 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let block = self.buf;
                self.process_block(&block, true);
                self.buf_len = 0;
            }
        }
        while data.len() >= 16 {
            let mut block = [0_u8; 16];
            block.copy_from_slice(&data[..16]);
            self.process_block(&block, true);
            data = &data[16..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn update_padded(&mut self, data: &[u8]) {
        self.update(data);
        self.pad_current_block();
    }

    pub fn pad_current_block(&mut self) {
        if self.buf_len > 0 {
            let rem = 16 - self.buf_len;
            let zeros = [0_u8; 16];
            self.update(&zeros[..rem]);
        }
    }

    fn process_block(&mut self, block: &[u8; 16], full: bool) {
        let mut padded = [0_u8; 17];
        if full {
            padded[..16].copy_from_slice(block);
            padded[16] = 1;
        } else {
            padded[..self.buf_len].copy_from_slice(&block[..self.buf_len]);
            padded[self.buf_len] = 1;
        }
        let h0 = self.h[0] + u64::from(load_u32_le(&padded, 0) & 0x3ff_ffff);
        let h1 = self.h[1] + u64::from((load_u32_le(&padded, 3) >> 2) & 0x3ff_ffff);
        let h2 = self.h[2] + u64::from((load_u32_le(&padded, 6) >> 4) & 0x3ff_ffff);
        let h3 = self.h[3] + u64::from((load_u32_le(&padded, 9) >> 6) & 0x3ff_ffff);
        let h4 =
            self.h[4] + u64::from((load_u32_le(&padded, 12) >> 8) | (u32::from(padded[16]) << 24));

        let d0 = u128::from(h0) * u128::from(self.r[0])
            + u128::from(h1) * u128::from(self.s_r[3])
            + u128::from(h2) * u128::from(self.s_r[2])
            + u128::from(h3) * u128::from(self.s_r[1])
            + u128::from(h4) * u128::from(self.s_r[0]);
        let mut d1 = u128::from(h0) * u128::from(self.r[1])
            + u128::from(h1) * u128::from(self.r[0])
            + u128::from(h2) * u128::from(self.s_r[3])
            + u128::from(h3) * u128::from(self.s_r[2])
            + u128::from(h4) * u128::from(self.s_r[1]);
        let mut d2 = u128::from(h0) * u128::from(self.r[2])
            + u128::from(h1) * u128::from(self.r[1])
            + u128::from(h2) * u128::from(self.r[0])
            + u128::from(h3) * u128::from(self.s_r[3])
            + u128::from(h4) * u128::from(self.s_r[2]);
        let mut d3 = u128::from(h0) * u128::from(self.r[3])
            + u128::from(h1) * u128::from(self.r[2])
            + u128::from(h2) * u128::from(self.r[1])
            + u128::from(h3) * u128::from(self.r[0])
            + u128::from(h4) * u128::from(self.s_r[3]);
        let mut d4 = u128::from(h0) * u128::from(self.r[4])
            + u128::from(h1) * u128::from(self.r[3])
            + u128::from(h2) * u128::from(self.r[2])
            + u128::from(h3) * u128::from(self.r[1])
            + u128::from(h4) * u128::from(self.r[0]);

        let mut c = d0 >> 26;
        let mut out0 = (d0 & 0x3ff_ffff) as u64;
        d1 += c;
        c = d1 >> 26;
        let mut out1 = (d1 & 0x3ff_ffff) as u64;
        d2 += c;
        c = d2 >> 26;
        let out2 = (d2 & 0x3ff_ffff) as u64;
        d3 += c;
        c = d3 >> 26;
        let out3 = (d3 & 0x3ff_ffff) as u64;
        d4 += c;
        c = d4 >> 26;
        let out4 = (d4 & 0x3ff_ffff) as u64;
        out0 += (c * 5) as u64;
        let c0 = out0 >> 26;
        out0 &= 0x3ff_ffff;
        out1 += c0;
        self.h = [out0, out1, out2, out3, out4];
    }

    pub fn finalize(mut self) -> [u8; TAG_LEN] {
        if self.buf_len > 0 {
            let block = self.buf;
            self.process_block(&block, false);
            self.buf_len = 0;
        }
        let mut h0 = self.h[0];
        let mut h1 = self.h[1];
        let mut h2 = self.h[2];
        let mut h3 = self.h[3];
        let mut h4 = self.h[4];

        let mut c = h1 >> 26;
        h1 &= 0x3ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x3ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x3ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x3ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x3ff_ffff;
        h1 += c;

        let mut g0 = h0.wrapping_add(5);
        c = g0 >> 26;
        g0 &= 0x3ff_ffff;
        let mut g1 = h1.wrapping_add(c);
        c = g1 >> 26;
        g1 &= 0x3ff_ffff;
        let mut g2 = h2.wrapping_add(c);
        c = g2 >> 26;
        g2 &= 0x3ff_ffff;
        let mut g3 = h3.wrapping_add(c);
        c = g3 >> 26;
        g3 &= 0x3ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        let mask = (g4 >> 63).wrapping_sub(1);
        g0 &= mask;
        g1 &= mask;
        g2 &= mask;
        g3 &= mask;
        let g4_masked = g4 & mask;
        let inv = !mask;
        h0 = (h0 & inv) | g0;
        h1 = (h1 & inv) | g1;
        h2 = (h2 & inv) | g2;
        h3 = (h3 & inv) | g3;
        h4 = (h4 & inv) | g4_masked;

        let mut f0 = ((h0) | (h1 << 26)) & 0xffff_ffff;
        let mut f1 = ((h1 >> 6) | (h2 << 20)) & 0xffff_ffff;
        let mut f2 = ((h2 >> 12) | (h3 << 14)) & 0xffff_ffff;
        let mut f3 = ((h3 >> 18) | (h4 << 8)) & 0xffff_ffff;

        f0 += u64::from(self.pad[0]);
        let carry0 = f0 >> 32;
        f1 += u64::from(self.pad[1]) + carry0;
        let carry1 = f1 >> 32;
        f2 += u64::from(self.pad[2]) + carry1;
        let carry2 = f2 >> 32;
        f3 += u64::from(self.pad[3]) + carry2;

        let mut tag = [0_u8; TAG_LEN];
        tag[0..4].copy_from_slice(&(f0 as u32).to_le_bytes());
        tag[4..8].copy_from_slice(&(f1 as u32).to_le_bytes());
        tag[8..12].copy_from_slice(&(f2 as u32).to_le_bytes());
        tag[12..16].copy_from_slice(&(f3 as u32).to_le_bytes());
        tag
    }
}

impl Drop for Poly1305 {
    fn drop(&mut self) {
        for limb in &mut self.r {
            *limb = 0;
        }
        for limb in &mut self.s_r {
            *limb = 0;
        }
        for word in &mut self.pad {
            *word = 0;
        }
        for limb in &mut self.h {
            *limb = 0;
        }
        zeroize_slice(&mut self.buf);
    }
}

pub fn poly1305_mac(one_time_key: &[u8; KEY_LEN], message: &[u8]) -> [u8; TAG_LEN] {
    let mut mac = Poly1305::new(one_time_key);
    mac.update(message);
    mac.finalize()
}

pub fn aead_seal(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<(Vec<u8>, [u8; TAG_LEN]), DocsightError> {
    let mut poly_key = poly1305_key_gen(key, nonce);
    let mut ciphertext = plaintext.to_vec();
    let mut cipher = ChaCha20Stream::new(key, 1, nonce);
    cipher.apply(&mut ciphertext)?;
    let mut mac = Poly1305::new(&poly_key);
    zeroize_slice(&mut poly_key);
    mac.update_padded(aad);
    mac.update_padded(&ciphertext);
    let mut lengths = [0_u8; 16];
    lengths[..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lengths[8..].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    mac.update(&lengths);
    Ok((ciphertext, mac.finalize()))
}

pub fn aead_open(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; TAG_LEN],
) -> Result<Vec<u8>, DocsightError> {
    let mut poly_key = poly1305_key_gen(key, nonce);
    let mut mac = Poly1305::new(&poly_key);
    zeroize_slice(&mut poly_key);
    mac.update_padded(aad);
    mac.update_padded(ciphertext);
    let mut lengths = [0_u8; 16];
    lengths[..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lengths[8..].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    mac.update(&lengths);
    let computed = mac.finalize();
    if !constant_time_eq(&computed, tag) {
        return Err(DocsightError::VerificationFailed {
            message: "AEAD authentication tag verification failed".to_owned(),
        });
    }
    let mut plaintext = ciphertext.to_vec();
    let mut cipher = ChaCha20Stream::new(key, 1, nonce);
    cipher.apply(&mut plaintext)?;
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(input: &str) -> Result<Vec<u8>, &'static str> {
        let filtered: Vec<u8> = input
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        if !filtered.len().is_multiple_of(2) {
            return Err("odd hex length");
        }
        let nibble = |byte: u8| -> Result<u8, &'static str> {
            match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                b'A'..=b'F' => Ok(byte - b'A' + 10),
                _ => Err("invalid hex byte"),
            }
        };
        let mut out = Vec::with_capacity(filtered.len() / 2);
        for chunk in filtered.chunks_exact(2) {
            out.push((nibble(chunk[0])? << 4) | nibble(chunk[1])?);
        }
        Ok(out)
    }

    fn unhex_array<const N: usize>(input: &str) -> Result<[u8; N], &'static str> {
        let bytes = unhex(input)?;
        bytes.try_into().map_err(|_| "unexpected hex array length")
    }

    #[test]
    fn rfc8439_chacha20_block_vector() -> Result<(), Box<dyn std::error::Error>> {
        let key: [u8; 32] =
            unhex_array("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")?;
        let nonce: [u8; 12] = unhex_array("000000090000004a00000000")?;
        let expected: [u8; 64] = unhex_array(
            "10f1e7e4d13b5915500fdd1fa32071c4 \
             c7d1f4c733c068030422aa9ac3d46c4e \
             d2826446079faa0914c2d705d98b02a2 \
             b5129cd1de164eb9cbd083e8a2503c4e",
        )?;
        assert_eq!(chacha20_block(&key, 1, &nonce), expected);
        Ok(())
    }

    #[test]
    fn rfc8439_chacha20_stream_vector() -> Result<(), Box<dyn std::error::Error>> {
        let key: [u8; 32] =
            unhex_array("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")?;
        let nonce: [u8; 12] = unhex_array("000000000000004a00000000")?;
        let mut buf = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        let expected = unhex(
            "6e2e359a2568f98041ba0728dd0d6981 \
             e97e7aec1d4360c20a27afccfd9fae0b \
             f91b65c5524733ab8f593dabcd62b357 \
             1639d624e65152ab8f530c359f0861d8 \
             07ca0dbf500d6a6156a38e088a22b65e \
             52bc514d16ccf806818ce91ab7793736 \
             5af90bbf74a35be6b40b8eedf2785e42 \
             874d",
        )?;
        let mut stream = ChaCha20Stream::new(&key, 1, &nonce);
        stream.apply(&mut buf)?;
        assert_eq!(buf, expected);
        Ok(())
    }

    #[test]
    fn rfc8439_poly1305_vector() -> Result<(), Box<dyn std::error::Error>> {
        let key: [u8; 32] =
            unhex_array("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")?;
        let msg = b"Cryptographic Forum Research Group";
        let expected: [u8; 16] = unhex_array("a8061dc1305136c6c22b8baf0c0127a9")?;
        assert_eq!(poly1305_mac(&key, msg), expected);
        Ok(())
    }

    #[test]
    fn rfc8439_aead_vector_and_tamper_rejection() -> Result<(), Box<dyn std::error::Error>> {
        let key: [u8; 32] =
            unhex_array("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")?;
        let nonce: [u8; 12] = unhex_array("070000004041424344454647")?;
        let aad: [u8; 12] = unhex_array("50515253c0c1c2c3c4c5c6c7")?;
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct = unhex(
            "d31a8d34648e60db7b86afbc53ef7ec2 \
             a4aded51296e08fea9e2b5a736ee62d6 \
             3dbea45e8ca9671282fafb69da92728b \
             1a71de0a9e060b2905d6a5b67ecd3b36 \
             92ddbd7f2d778b8c9803aee328091b58 \
             fab324e4fad675945585808b4831d7bc \
             3ff4def08e4b7a9de576d26586cec64b \
             6116",
        )?;
        let expected_tag: [u8; 16] = unhex_array("1ae10b594f09e26a7e902ecbd0600691")?;

        let (ct, tag) = aead_seal(&key, &nonce, &aad, plaintext)?;
        assert_eq!(ct, expected_ct);
        assert_eq!(tag, expected_tag);
        assert_eq!(aead_open(&key, &nonce, &aad, &ct, &tag)?, plaintext);

        let mut bad_ct = ct.clone();
        bad_ct[17] ^= 0x01;
        assert!(aead_open(&key, &nonce, &aad, &bad_ct, &tag).is_err());

        let mut bad_aad = aad;
        bad_aad[3] ^= 0x80;
        assert!(aead_open(&key, &nonce, &bad_aad, &ct, &tag).is_err());

        let mut bad_tag = tag;
        bad_tag[15] ^= 0x01;
        assert!(aead_open(&key, &nonce, &aad, &ct, &bad_tag).is_err());
        Ok(())
    }

    #[test]
    fn rfc6070_style_pbkdf2_hmac_sha256_vectors() -> Result<(), Box<dyn std::error::Error>> {
        let mut out = [0_u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut out)?;
        assert_eq!(
            out,
            unhex_array::<32>("120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b")?
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 2, &mut out)?;
        assert_eq!(
            out,
            unhex_array::<32>("ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43")?
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut out)?;
        assert_eq!(
            out,
            unhex_array::<32>("c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a")?
        );
        Ok(())
    }

    #[test]
    fn envelope_stream_rejects_every_single_bit_flip() -> Result<(), Box<dyn std::error::Error>> {
        let (meta, master_key) = EncryptionMeta::create(b"unit-test-passphrase", 128)?;
        let encoded_meta = meta.encode()?;
        let decoded_meta = EncryptionMeta::decode(&encoded_meta)?;
        assert_eq!(decoded_meta, meta);
        assert!(decoded_meta.verify(b"wrong-passphrase").is_err());
        let verified_key = decoded_meta.verify(b"unit-test-passphrase")?;

        let payload = b"confidential evidence payload 0123456789abcdef";
        let key_digest = [0x42_u8; 32];
        let mut sealed = Vec::new();
        let mut cursor = io::Cursor::new(payload);
        let written = seal_envelope_stream(
            &master_key,
            EnvelopePurpose::ArtifactEntry,
            key_digest,
            &mut cursor,
            payload.len() as u64,
            &mut sealed,
        )?;
        assert_eq!(written as usize, sealed.len());

        let temp_dir = tempfile::tempdir()?;
        let (_, mut recovered_file) = open_envelope_stream_to_tempfile(
            &verified_key,
            EnvelopePurpose::ArtifactEntry,
            Some(key_digest),
            &mut io::Cursor::new(&sealed),
            temp_dir.path(),
        )?;
        let mut recovered = Vec::new();
        recovered_file.read_to_end(&mut recovered)?;
        drop(recovered_file);
        assert_eq!(recovered, payload);
        assert_eq!(std::fs::read_dir(temp_dir.path())?.count(), 0);

        for byte_idx in 0..sealed.len() {
            let mut tampered = sealed.clone();
            tampered[byte_idx] ^= 0x01;
            let result = open_envelope_stream_to_tempfile(
                &verified_key,
                EnvelopePurpose::ArtifactEntry,
                Some(key_digest),
                &mut io::Cursor::new(&tampered),
                temp_dir.path(),
            );
            assert!(result.is_err(), "bit flip at byte {byte_idx} was accepted");
            assert_eq!(std::fs::read_dir(temp_dir.path())?.count(), 0);
        }
        Ok(())
    }
}
