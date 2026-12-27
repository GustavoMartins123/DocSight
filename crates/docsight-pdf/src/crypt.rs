use crate::syntax::{ObjectRef, Value, malformed};
use aes::cipher::{
    Array, BlockCipherDecrypt, BlockCipherEncrypt, BlockModeDecrypt, KeyInit, KeyIvInit,
    block_padding::NoPadding,
};
use docsight_core::DocsightError;
use md5::Md5;
use rc4::{Rc4, StreamCipher};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::collections::BTreeMap;
use std::io::{self, Read};

const PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

const MAX_KEY_BYTES: usize = 32;
const MAX_HARDENED_ROUNDS: usize = 287;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cipher {
    Rc4,
    Aes,
    None,
}

struct ObjectKey {
    bytes: [u8; MAX_KEY_BYTES],
    len: usize,
}

impl ObjectKey {
    fn from_slice(slice: &[u8]) -> Result<Self, DocsightError> {
        if slice.len() > MAX_KEY_BYTES {
            return Err(malformed("encryption key exceeds maximum length"));
        }
        let mut bytes = [0_u8; MAX_KEY_BYTES];
        bytes[..slice.len()].copy_from_slice(slice);
        Ok(Self {
            bytes,
            len: slice.len(),
        })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Decryptor {
    key: [u8; MAX_KEY_BYTES],
    key_len: usize,
    stream_cipher: Cipher,
    string_cipher: Cipher,
    revision: u8,
}

impl Decryptor {
    pub fn from_encrypt_dictionary(
        dictionary: &BTreeMap<String, Value>,
        first_id: &[u8],
        password: &[u8],
    ) -> Result<Self, DocsightError> {
        match dictionary.get("Filter") {
            Some(Value::Name(name)) if name == "Standard" => {}
            Some(Value::Name(name)) => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF security handler {name}"),
                });
            }
            _ => return Err(malformed("encryption dictionary has no Filter name")),
        }

        let version = integer(dictionary, "V")?.unwrap_or(0);
        let revision = integer(dictionary, "R")?
            .ok_or_else(|| malformed("encryption dictionary has no R revision"))?;
        let permissions = integer(dictionary, "P")?
            .ok_or_else(|| malformed("encryption dictionary has no P permissions"))?;
        let owner = byte_string(dictionary, "O")?;
        let user = byte_string(dictionary, "U")?;
        let encrypt_metadata = match dictionary.get("EncryptMetadata") {
            Some(Value::Bool(value)) => *value,
            None => true,
            _ => return Err(malformed("EncryptMetadata must be a boolean")),
        };

        let revision = u8::try_from(revision)
            .map_err(|_| malformed("encryption revision is outside the supported range"))?;

        if version == 5 || revision >= 5 {
            let key = aes256_key(
                dictionary,
                password,
                &owner,
                &user,
                permissions,
                encrypt_metadata,
                revision,
            )?;
            let key = ObjectKey::from_slice(&key)?;
            return Ok(Self {
                key: key.bytes,
                key_len: key.len,
                stream_cipher: Cipher::Aes,
                string_cipher: Cipher::Aes,
                revision,
            });
        }

        let length_bits = integer(dictionary, "Length")?.unwrap_or(40);
        let key_bytes = usize::try_from(length_bits / 8)
            .map_err(|_| malformed("encryption key length is outside the supported range"))?;
        if !(5..=16).contains(&key_bytes) {
            return Err(malformed("encryption key length must be 40 to 128 bits"));
        }

        let (stream_cipher, string_cipher, effective_bytes) = match version {
            1 | 2 => (Cipher::Rc4, Cipher::Rc4, key_bytes),
            4 => crypt_filters(dictionary, key_bytes)?,
            other => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF encryption version {other}"),
                });
            }
        };

        let key = legacy_key(
            password,
            &owner,
            permissions,
            first_id,
            revision,
            effective_bytes,
            encrypt_metadata,
        );
        let expected = expected_user_value(&key, first_id, revision)?;
        let matches = match revision {
            2 => user.len() >= 32 && expected[..32] == user[..32],
            _ => user.len() >= 16 && expected[..16] == user[..16],
        };
        if !matches {
            return Err(DocsightError::EncryptedDocument);
        }

        let key = ObjectKey::from_slice(&key)?;
        Ok(Self {
            key: key.bytes,
            key_len: key.len,
            stream_cipher,
            string_cipher,
            revision,
        })
    }

    pub fn decrypt_stream_reader<'a, R: Read + 'a>(
        &self,
        reference: ObjectRef,
        reader: R,
    ) -> Result<Box<dyn Read + 'a>, DocsightError> {
        match self.stream_cipher {
            Cipher::None => Ok(Box::new(reader)),
            Cipher::Rc4 => {
                let key = self.object_key(Cipher::Rc4, reference)?;
                let rc4 = Rc4::new_from_slice(key.as_slice())
                    .map_err(|_| malformed("RC4 key length is not supported"))?;
                Ok(Box::new(Rc4Reader { inner: reader, rc4 }))
            }
            Cipher::Aes => {
                let key = self.object_key(Cipher::Aes, reference)?;
                let cipher = match key.len {
                    16 => AesBlockCipher::Aes128(Box::new(
                        aes::Aes128::new_from_slice(key.as_slice())
                            .map_err(|_| malformed("AES-128 key length is not supported"))?,
                    )),
                    32 => AesBlockCipher::Aes256(Box::new(
                        aes::Aes256::new_from_slice(key.as_slice())
                            .map_err(|_| malformed("AES-256 key length is not supported"))?,
                    )),
                    _ => return Err(malformed("AES key length is not supported")),
                };
                Ok(Box::new(AesCbcReader::new(reader, cipher)))
            }
        }
    }

    pub fn decrypt_string(
        &self,
        reference: ObjectRef,
        data: &[u8],
    ) -> Result<Vec<u8>, DocsightError> {
        self.decrypt(self.string_cipher, reference, data)
    }

    fn decrypt(
        &self,
        cipher: Cipher,
        reference: ObjectRef,
        data: &[u8],
    ) -> Result<Vec<u8>, DocsightError> {
        match cipher {
            Cipher::None => Ok(data.to_vec()),
            Cipher::Rc4 => {
                let key = self.object_key(cipher, reference)?;
                let mut output = data.to_vec();
                let mut rc4 = Rc4::new_from_slice(key.as_slice())
                    .map_err(|_| malformed("RC4 key length is not supported"))?;
                rc4.apply_keystream(&mut output);
                Ok(output)
            }
            Cipher::Aes => {
                let key = self.object_key(cipher, reference)?;
                decrypt_aes_cbc(key.as_slice(), data)
            }
        }
    }

    fn object_key(&self, cipher: Cipher, reference: ObjectRef) -> Result<ObjectKey, DocsightError> {
        let base_key = &self.key[..self.key_len];
        if self.revision >= 5 {
            return ObjectKey::from_slice(base_key);
        }
        let mut hasher = Md5::new();
        hasher.update(base_key);
        hasher.update(&reference.number.to_le_bytes()[..3]);
        hasher.update(&reference.generation.to_le_bytes()[..2]);
        if cipher == Cipher::Aes {
            hasher.update([0x73, 0x41, 0x6C, 0x54]);
        }
        let digest = hasher.finalize();
        let length = (base_key.len() + 5).min(16);
        ObjectKey::from_slice(&digest[..length])
    }
}

fn crypt_filters(
    dictionary: &BTreeMap<String, Value>,
    key_bytes: usize,
) -> Result<(Cipher, Cipher, usize), DocsightError> {
    let filters = match dictionary.get("CF") {
        Some(Value::Dict(filters)) => filters.clone(),
        None => BTreeMap::new(),
        _ => return Err(malformed("CF must be a dictionary of crypt filters")),
    };
    let named = |name: &str| -> Result<(Cipher, usize), DocsightError> {
        if name == "Identity" {
            return Ok((Cipher::None, key_bytes));
        }
        let Some(Value::Dict(filter)) = filters.get(name) else {
            return Err(malformed("crypt filter name is not declared in CF"));
        };
        let method = match filter.get("CFM") {
            Some(Value::Name(method)) => method.as_str(),
            _ => return Err(malformed("crypt filter has no CFM method")),
        };
        let explicit_length = integer(filter, "Length")?;
        let length = match explicit_length {
            Some(value) => usize::try_from(value)
                .map_err(|_| malformed("crypt filter length is outside the supported range"))?,
            None => key_bytes,
        };
        match method {
            "V2" => {
                if !(5..=16).contains(&length) {
                    return Err(malformed("crypt filter V2 length must be 5 to 16 bytes"));
                }
                Ok((Cipher::Rc4, length))
            }
            "AESV2" => {
                if explicit_length.is_some() && length != 16 {
                    return Err(malformed("crypt filter AESV2 length must be 16 bytes"));
                }
                Ok((Cipher::Aes, 16))
            }
            "None" => {
                if explicit_length.is_some() && !(5..=16).contains(&length) {
                    return Err(malformed("crypt filter None length must be 5 to 16 bytes"));
                }
                Ok((Cipher::None, length))
            }
            other => Err(DocsightError::UnsupportedFeature {
                feature: format!("PDF crypt filter method {other}"),
            }),
        }
    };
    let stream_name = match dictionary.get("StmF") {
        Some(Value::Name(name)) => name.clone(),
        None => "Identity".to_owned(),
        _ => return Err(malformed("StmF must be a name")),
    };
    let string_name = match dictionary.get("StrF") {
        Some(Value::Name(name)) => name.clone(),
        None => "Identity".to_owned(),
        _ => return Err(malformed("StrF must be a name")),
    };
    let (stream_cipher, stream_length) = named(&stream_name)?;
    let (string_cipher, _) = named(&string_name)?;
    Ok((stream_cipher, string_cipher, stream_length))
}

fn legacy_key(
    password: &[u8],
    owner: &[u8],
    permissions: i64,
    first_id: &[u8],
    revision: u8,
    key_bytes: usize,
    encrypt_metadata: bool,
) -> Vec<u8> {
    let mut hasher = Md5::new();
    hasher.update(padded_password(password));
    let mut owner_value = [0_u8; 32];
    let copied = owner.len().min(32);
    owner_value[..copied].copy_from_slice(&owner[..copied]);
    hasher.update(owner_value);
    hasher.update((permissions as i32).to_le_bytes());
    hasher.update(first_id);
    if revision >= 4 && !encrypt_metadata {
        hasher.update([0xFF, 0xFF, 0xFF, 0xFF]);
    }
    let mut digest = hasher.finalize();
    if revision >= 3 {
        for _ in 0..50 {
            let mut round = Md5::new();
            round.update(&digest[..key_bytes.min(16)]);
            digest = round.finalize();
        }
    }
    digest[..key_bytes.min(16)].to_vec()
}

fn expected_user_value(
    key: &[u8],
    first_id: &[u8],
    revision: u8,
) -> Result<Vec<u8>, DocsightError> {
    if revision == 2 {
        let mut value = PADDING.to_vec();
        let mut rc4 =
            Rc4::new_from_slice(key).map_err(|_| malformed("RC4 key length is not supported"))?;
        rc4.apply_keystream(&mut value);
        return Ok(value);
    }
    let mut hasher = Md5::new();
    hasher.update(PADDING);
    hasher.update(first_id);
    let mut value = hasher.finalize().to_vec();
    let mut rc4 =
        Rc4::new_from_slice(key).map_err(|_| malformed("RC4 key length is not supported"))?;
    rc4.apply_keystream(&mut value);
    for round in 1_u8..=19 {
        let rotated: Vec<u8> = key.iter().map(|byte| byte ^ round).collect();
        let mut cipher = Rc4::new_from_slice(&rotated)
            .map_err(|_| malformed("RC4 key length is not supported"))?;
        cipher.apply_keystream(&mut value);
    }
    value.resize(32, 0);
    Ok(value)
}

fn aes256_key(
    dictionary: &BTreeMap<String, Value>,
    password: &[u8],
    owner: &[u8],
    user: &[u8],
    permissions: i64,
    encrypt_metadata: bool,
    revision: u8,
) -> Result<Vec<u8>, DocsightError> {
    if user.len() < 48 {
        return Err(malformed("AES-256 encryption requires a 48 byte U value"));
    }
    let validation_salt = &user[32..40];
    let key_salt = &user[40..48];
    let key = if hardened_hash(password, validation_salt, &[], revision)? != user[..32] {
        if owner.len() >= 48
            && hardened_hash(password, &owner[32..40], &user[..48], revision)? == owner[..32]
        {
            owner_file_key(dictionary, password, owner, user, revision)?
        } else {
            return Err(DocsightError::EncryptedDocument);
        }
    } else {
        let intermediate = hardened_hash(password, key_salt, &[], revision)?;
        let encrypted = byte_string(dictionary, "UE")?;
        if encrypted.len() != 32 {
            return Err(malformed("AES-256 encryption requires a 32 byte UE value"));
        }
        decrypt_aes_cbc_no_iv(&intermediate, &encrypted)?
    };
    verify_perms(dictionary, &key, permissions, encrypt_metadata)?;
    Ok(key)
}

fn verify_perms(
    dictionary: &BTreeMap<String, Value>,
    key: &[u8],
    permissions: i64,
    encrypt_metadata: bool,
) -> Result<(), DocsightError> {
    let encrypted = byte_string(dictionary, "Perms")?;
    if encrypted.len() != 16 {
        return Err(malformed(
            "AES-256 encryption requires a 16 byte Perms value",
        ));
    }
    let block: [u8; 16] = encrypted
        .try_into()
        .map_err(|_| malformed("AES-256 Perms value has an invalid length"))?;
    let mut block = Array::from(block);
    let cipher = aes::Aes256::new_from_slice(key)
        .map_err(|_| malformed("AES-256 key length is not supported"))?;
    cipher.decrypt_block(&mut block);
    let permission_bits = if let Ok(value) = i32::try_from(permissions) {
        value as u32
    } else if let Ok(value) = u32::try_from(permissions) {
        value
    } else {
        return Err(malformed(
            "AES-256 permissions value is outside the supported range",
        ));
    };
    let mut expected = [0xff_u8; 16];
    expected[..4].copy_from_slice(&permission_bits.to_le_bytes());
    expected[4..8].copy_from_slice(&[0xff; 4]);
    expected[8] = if encrypt_metadata { b'T' } else { b'F' };
    expected[9..12].copy_from_slice(b"adb");
    if block[..12] != expected[..12] {
        return Err(malformed("AES-256 Perms validation failed"));
    }
    Ok(())
}

fn owner_file_key(
    dictionary: &BTreeMap<String, Value>,
    password: &[u8],
    owner: &[u8],
    user: &[u8],
    revision: u8,
) -> Result<Vec<u8>, DocsightError> {
    let intermediate = hardened_hash(password, &owner[40..48], &user[..48], revision)?;
    let encrypted = byte_string(dictionary, "OE")?;
    if encrypted.len() != 32 {
        return Err(malformed("AES-256 encryption requires a 32 byte OE value"));
    }
    decrypt_aes_cbc_no_iv(&intermediate, &encrypted)
}

fn run_hardened_rounds(
    initial: &[u8],
    mut step: impl FnMut(&[u8], &mut [u8; 64]) -> Result<(usize, u8), DocsightError>,
) -> Result<[u8; 32], DocsightError> {
    if initial.len() > 64 {
        return Err(malformed(
            "AES-256 hardened hash input exceeded digest buffer",
        ));
    }
    let mut digest = [0_u8; 64];
    let mut next_digest = [0_u8; 64];
    digest[..initial.len()].copy_from_slice(initial);
    let mut digest_len = initial.len();
    for round in 0..MAX_HARDENED_ROUNDS {
        let (next_len, last_byte) = step(&digest[..digest_len], &mut next_digest)?;
        if next_len > 64 {
            return Err(malformed(
                "AES-256 hardened hash produced an oversized digest",
            ));
        }
        digest[..next_len].copy_from_slice(&next_digest[..next_len]);
        digest_len = next_len;
        let rounds = round + 1;
        if rounds >= 64 && usize::from(last_byte) <= rounds - 32 {
            let mut result = [0_u8; 32];
            result.copy_from_slice(&digest[..32]);
            return Ok(result);
        }
    }
    Err(malformed("AES-256 hardened hash exceeded maximum rounds"))
}

fn hardened_hash(
    password: &[u8],
    salt: &[u8],
    extra: &[u8],
    revision: u8,
) -> Result<Vec<u8>, DocsightError> {
    let mut hasher = Sha256::new();
    hasher.update(password);
    hasher.update(salt);
    hasher.update(extra);
    let initial = hasher.finalize();
    if revision < 6 {
        return Ok(initial.to_vec());
    }

    let max_block_len = (password.len() + 64 + extra.len())
        .checked_mul(64)
        .ok_or_else(|| malformed("AES-256 hardened hash input overflowed"))?;
    let mut block = Vec::with_capacity(max_block_len);
    let result = run_hardened_rounds(&initial, |current, next_digest| {
        if current.len() < 32 {
            return Err(malformed("AES-256 hardened hash produced a short digest"));
        }
        block.clear();
        for _ in 0..64 {
            block.extend_from_slice(password);
            block.extend_from_slice(current);
            block.extend_from_slice(extra);
        }
        encrypt_aes_cbc_no_padding_in_place(&current[..16], &current[16..32], &mut block)?;
        let modulo: u32 = block[..16].iter().map(|byte| u32::from(*byte)).sum();
        let next_len = match modulo % 3 {
            0 => {
                let sum = Sha256::digest(&block);
                next_digest[..32].copy_from_slice(&sum);
                32
            }
            1 => {
                let sum = Sha384::digest(&block);
                next_digest[..48].copy_from_slice(&sum);
                48
            }
            _ => {
                let sum = Sha512::digest(&block);
                next_digest[..64].copy_from_slice(&sum);
                64
            }
        };
        let last = *block
            .last()
            .ok_or_else(|| malformed("AES-256 hardened hash produced empty ciphertext"))?;
        Ok((next_len, last))
    })?;
    Ok(result.to_vec())
}

type Aes128CbcDecryptor = cbc::Decryptor<aes::Aes128>;
type Aes256CbcDecryptor = cbc::Decryptor<aes::Aes256>;

fn decrypt_aes_cbc(key: &[u8], data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    if data.len() < 16 {
        return Err(malformed("AES encrypted data is shorter than its own IV"));
    }
    let (iv, body) = data.split_at(16);
    if !body.len().is_multiple_of(16) {
        return Err(malformed(
            "AES encrypted data is not a multiple of the block size",
        ));
    }
    let mut output = body.to_vec();
    match key.len() {
        16 => Aes128CbcDecryptor::new_from_slices(key, iv)
            .map_err(|_| malformed("AES-128 key or IV length is not supported"))?
            .decrypt_padded::<NoPadding>(&mut output)
            .map_err(|_| malformed("AES-128 decryption failed"))?,
        32 => Aes256CbcDecryptor::new_from_slices(key, iv)
            .map_err(|_| malformed("AES-256 key or IV length is not supported"))?
            .decrypt_padded::<NoPadding>(&mut output)
            .map_err(|_| malformed("AES-256 decryption failed"))?,
        _ => return Err(malformed("AES key length is not supported")),
    };
    strip_pkcs7(output)
}

fn decrypt_aes_cbc_no_iv(key: &[u8], data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut output = data.to_vec();
    Aes256CbcDecryptor::new_from_slices(key, &[0_u8; 16])
        .map_err(|_| malformed("AES-256 key length is not supported"))?
        .decrypt_padded::<NoPadding>(&mut output)
        .map_err(|_| malformed("AES-256 decryption failed"))?;
    Ok(output)
}

fn encrypt_aes_cbc_no_padding_in_place(
    key: &[u8],
    iv: &[u8],
    data: &mut [u8],
) -> Result<(), DocsightError> {
    if !data.len().is_multiple_of(16) {
        return Err(malformed("AES input is not a multiple of the block size"));
    }
    if iv.len() != 16 {
        return Err(malformed("AES IV length is not supported"));
    }
    let cipher = aes::Aes128::new_from_slice(key)
        .map_err(|_| malformed("AES-128 key length is not supported"))?;
    let mut previous = [0_u8; 16];
    previous.copy_from_slice(iv);
    for chunk in data.chunks_exact_mut(16) {
        let mut block = [0_u8; 16];
        for (index, byte) in block.iter_mut().enumerate() {
            *byte = chunk[index] ^ previous[index];
        }
        let mut array = Array::from(block);
        cipher.encrypt_block(&mut array);
        previous.copy_from_slice(&array);
        chunk.copy_from_slice(&array);
    }
    Ok(())
}

const AES_STREAM_BUF_BYTES: usize = 64 * 1024;

struct Rc4Reader<R: Read> {
    inner: R,
    rc4: Rc4,
}

impl<R: Read> Read for Rc4Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        if count > 0 {
            self.rc4.apply_keystream(&mut buf[..count]);
        }
        Ok(count)
    }
}

enum AesBlockCipher {
    Aes128(Box<aes::Aes128>),
    Aes256(Box<aes::Aes256>),
}

impl AesBlockCipher {
    fn decrypt_block(&self, block: &mut [u8; 16]) {
        let mut array = Array::from(*block);
        match self {
            Self::Aes128(cipher) => cipher.decrypt_block(&mut array),
            Self::Aes256(cipher) => cipher.decrypt_block(&mut array),
        }
        *block = array.into();
    }
}

struct AesCbcReader<R: Read> {
    inner: R,
    cipher: AesBlockCipher,
    prev_ct: [u8; 16],
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    out_pos: usize,
    held_block: Option<[u8; 16]>,
    iv_read: bool,
    eof_reached: bool,
}

impl<R: Read> AesCbcReader<R> {
    fn new(inner: R, cipher: AesBlockCipher) -> Self {
        Self {
            inner,
            cipher,
            prev_ct: [0_u8; 16],
            in_buf: vec![0_u8; AES_STREAM_BUF_BYTES],
            out_buf: Vec::new(),
            out_pos: 0,
            held_block: None,
            iv_read: false,
            eof_reached: false,
        }
    }

    fn read_iv(&mut self) -> io::Result<()> {
        let mut filled = 0_usize;
        while filled < 16 {
            match self.inner.read(&mut self.prev_ct[filled..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "AES encrypted data is shorter than its own IV",
                    ));
                }
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        self.iv_read = true;
        Ok(())
    }

    fn refill(&mut self) -> io::Result<()> {
        while self.out_pos >= self.out_buf.len() && !self.eof_reached {
            if !self.iv_read {
                self.read_iv()?;
            }
            let mut filled = 0_usize;
            loop {
                match self.inner.read(&mut self.in_buf[filled..]) {
                    Ok(0) => {
                        if filled == 0 {
                            self.eof_reached = true;
                            self.out_buf.clear();
                            self.out_pos = 0;
                            if let Some(last) = self.held_block.take() {
                                let padding = usize::from(last[15]);
                                if padding == 0 || padding > 16 {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "AES decrypted data has invalid padding",
                                    ));
                                }
                                let start = 16 - padding;
                                if last[start..]
                                    .iter()
                                    .any(|byte| usize::from(*byte) != padding)
                                {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "AES decrypted data has invalid padding",
                                    ));
                                }
                                self.out_buf.extend_from_slice(&last[..start]);
                            }
                            return Ok(());
                        }
                        if !filled.is_multiple_of(16) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "AES encrypted data is not a multiple of the block size",
                            ));
                        }
                        break;
                    }
                    Ok(read) => {
                        filled += read;
                        if filled.is_multiple_of(16) || filled == self.in_buf.len() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            if !filled.is_multiple_of(16) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AES encrypted data is not a multiple of the block size",
                ));
            }
            self.out_buf.clear();
            self.out_pos = 0;
            for chunk in self.in_buf[..filled].chunks_exact(16) {
                let mut ct = [0_u8; 16];
                ct.copy_from_slice(chunk);
                let mut pt = ct;
                self.cipher.decrypt_block(&mut pt);
                for (byte, prev) in pt.iter_mut().zip(self.prev_ct.iter()) {
                    *byte ^= *prev;
                }
                self.prev_ct = ct;
                if let Some(previous_plain) = self.held_block.replace(pt) {
                    self.out_buf.extend_from_slice(&previous_plain);
                }
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for AesCbcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.refill()?;
        let available = &self.out_buf[self.out_pos..];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.out_pos += count;
        Ok(count)
    }
}

fn strip_pkcs7(mut data: Vec<u8>) -> Result<Vec<u8>, DocsightError> {
    let Some(padding) = data.last().copied() else {
        return Ok(data);
    };
    let padding = usize::from(padding);
    if padding == 0 || padding > 16 || padding > data.len() {
        return Err(malformed("AES decrypted data has invalid padding"));
    }
    let start = data.len() - padding;
    if data[start..]
        .iter()
        .any(|byte| usize::from(*byte) != padding)
    {
        return Err(malformed("AES decrypted data has invalid padding"));
    }
    data.truncate(start);
    Ok(data)
}

fn padded_password(password: &[u8]) -> [u8; 32] {
    let mut padded = [0_u8; 32];
    let copied = password.len().min(32);
    padded[..copied].copy_from_slice(&password[..copied]);
    padded[copied..].copy_from_slice(&PADDING[..32 - copied]);
    padded
}

fn integer(dictionary: &BTreeMap<String, Value>, key: &str) -> Result<Option<i64>, DocsightError> {
    match dictionary.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(value)) => Ok(Some(*value)),
        Some(_) => Err(malformed("encryption dictionary entry must be an integer")),
    }
}

fn byte_string(dictionary: &BTreeMap<String, Value>, key: &str) -> Result<Vec<u8>, DocsightError> {
    match dictionary.get(key) {
        Some(Value::String(bytes)) => {
            if bytes.len() > MAX_KEY_BYTES * 8 {
                return Err(malformed("encryption dictionary string is too long"));
            }
            Ok(bytes.clone())
        }
        None => Ok(Vec::new()),
        Some(_) => Err(malformed("encryption dictionary entry must be a string")),
    }
}

#[cfg(test)]
mod tests {
    use super::hardened_hash;

    #[test]
    fn r6_hardened_hash_matches_the_standard_vector() -> Result<(), Box<dyn std::error::Error>> {
        let digest = hardened_hash(b"test-only-password", &[0, 1, 2, 3, 4, 5, 6, 7], &[], 6)?;
        let encoded = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            encoded,
            "68e0a08a44140219b584ea2cd51ac4b522b08feca3613e5101e9167ce8266840"
        );
        Ok(())
    }

    #[test]
    fn r6_hardened_hash_stops_when_round_64_last_byte_is_32()
    -> Result<(), Box<dyn std::error::Error>> {
        let digest = hardened_hash(b"boundary-751", &[0, 1, 2, 3, 4, 5, 6, 7], &[], 6)?;
        let encoded = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            encoded,
            "8231416444c7498f51f1472f30ba8b37d2f0dd8ebbb1e6c0c0b39a330d4fad4b"
        );
        Ok(())
    }

    #[test]
    fn r6_hardened_hash_continues_past_round_256_through_round_287()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut calls = 0_usize;
        let digest = super::run_hardened_rounds(&[0_u8; 32], |_, out| {
            calls += 1;
            out[..48].fill(calls as u8);
            Ok((48, 225))
        })?;
        assert_eq!(calls, 257);
        assert_eq!(digest, [1_u8; 32]);

        let mut max_calls = 0_usize;
        let max_digest = super::run_hardened_rounds(&[0_u8; 32], |_, out| {
            max_calls += 1;
            out[..48].fill((max_calls % 251) as u8);
            Ok((48, 255))
        })?;
        assert_eq!(max_calls, 287);
        assert_eq!(max_digest, [(287 % 251) as u8; 32]);
        Ok(())
    }

    #[test]
    fn stack_object_key_derives_legacy_rc4_aes_and_r5_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{Cipher, Decryptor, ObjectKey};
        use crate::syntax::ObjectRef;
        use md5::{Digest as _, Md5};

        let reference = ObjectRef {
            number: 7,
            generation: 2,
        };
        let base = [0x11_u8; 16];
        let legacy = Decryptor {
            key: ObjectKey::from_slice(&base)?.bytes,
            key_len: 16,
            stream_cipher: Cipher::Aes,
            string_cipher: Cipher::Rc4,
            revision: 4,
        };
        let mut expected_rc4 = Md5::new();
        expected_rc4.update(base);
        expected_rc4.update(&7_u32.to_le_bytes()[..3]);
        expected_rc4.update(&2_u16.to_le_bytes()[..2]);
        assert_eq!(
            legacy.object_key(Cipher::Rc4, reference)?.as_slice(),
            &expected_rc4.finalize()[..16]
        );

        let mut expected_aes = Md5::new();
        expected_aes.update(base);
        expected_aes.update(&7_u32.to_le_bytes()[..3]);
        expected_aes.update(&2_u16.to_le_bytes()[..2]);
        expected_aes.update([0x73, 0x41, 0x6C, 0x54]);
        assert_eq!(
            legacy.object_key(Cipher::Aes, reference)?.as_slice(),
            &expected_aes.finalize()[..16]
        );

        let aes256_base = [0x42_u8; 32];
        let modern = Decryptor {
            key: aes256_base,
            key_len: 32,
            stream_cipher: Cipher::Aes,
            string_cipher: Cipher::Aes,
            revision: 6,
        };
        assert_eq!(
            modern.object_key(Cipher::Aes, reference)?.as_slice(),
            &aes256_base
        );
        Ok(())
    }

    #[test]
    fn v4_crypt_filter_accepts_byte_lengths_and_rejects_bit_lengths() {
        use super::{Cipher, crypt_filters};
        use crate::syntax::Value;
        use docsight_core::DocsightError;
        use std::collections::BTreeMap;

        let make_dict = |method: &str, length: Option<i64>| {
            let mut filter = BTreeMap::new();
            filter.insert("CFM".to_owned(), Value::Name(method.to_owned()));
            if let Some(length) = length {
                filter.insert("Length".to_owned(), Value::Int(length));
            }
            let mut cf = BTreeMap::new();
            cf.insert("StdCF".to_owned(), Value::Dict(filter));
            let mut dict = BTreeMap::new();
            dict.insert("CF".to_owned(), Value::Dict(cf));
            dict.insert("StmF".to_owned(), Value::Name("StdCF".to_owned()));
            dict.insert("StrF".to_owned(), Value::Name("StdCF".to_owned()));
            dict
        };

        assert_eq!(
            crypt_filters(&make_dict("V2", Some(5)), 16).ok(),
            Some((Cipher::Rc4, Cipher::Rc4, 5))
        );
        assert_eq!(
            crypt_filters(&make_dict("V2", Some(16)), 16).ok(),
            Some((Cipher::Rc4, Cipher::Rc4, 16))
        );
        assert_eq!(
            crypt_filters(&make_dict("AESV2", Some(16)), 16).ok(),
            Some((Cipher::Aes, Cipher::Aes, 16))
        );
        assert_eq!(
            crypt_filters(&make_dict("AESV2", None), 5).ok(),
            Some((Cipher::Aes, Cipher::Aes, 16))
        );
        for invalid in [
            ("V2", Some(128)),
            ("V2", Some(40)),
            ("V2", Some(4)),
            ("V2", Some(17)),
            ("V2", Some(0)),
            ("V2", Some(-8)),
            ("AESV2", Some(128)),
            ("AESV2", Some(8)),
            ("AESV2", Some(0)),
            ("None", Some(128)),
            ("None", Some(0)),
        ] {
            assert!(
                matches!(
                    crypt_filters(&make_dict(invalid.0, invalid.1), 16),
                    Err(DocsightError::MalformedDocument { .. })
                ),
                "expected MalformedDocument for {invalid:?}"
            );
        }
    }

    #[test]
    fn decrypt_stream_reader_matches_rc4_and_aes_with_single_byte_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{Cipher, Decryptor, ObjectKey, encrypt_aes_cbc_no_padding_in_place};
        use crate::syntax::ObjectRef;
        use aes::cipher::{BlockCipherEncrypt, KeyInit, array::Array};
        use rc4::StreamCipher;
        use std::io::{self, Read};

        struct SingleByteReader<'a>(&'a [u8]);

        impl Read for SingleByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }

        let reference = ObjectRef {
            number: 12,
            generation: 1,
        };
        let plaintext: Vec<u8> = (0..1000_usize).map(|idx| (idx % 251) as u8).collect();
        let base_16 = [0x2A_u8; 16];

        let rc4_dec = Decryptor {
            key: ObjectKey::from_slice(&base_16)?.bytes,
            key_len: 16,
            stream_cipher: Cipher::Rc4,
            string_cipher: Cipher::Rc4,
            revision: 3,
        };
        let mut rc4_ct = plaintext.clone();
        let rc4_key = rc4_dec.object_key(Cipher::Rc4, reference)?;
        let mut rc4 = rc4::Rc4::new_from_slice(rc4_key.as_slice())?;
        rc4.apply_keystream(&mut rc4_ct);
        let mut rc4_out = Vec::new();
        rc4_dec
            .decrypt_stream_reader(reference, SingleByteReader(&rc4_ct))?
            .read_to_end(&mut rc4_out)?;
        assert_eq!(rc4_out, plaintext);

        let aes128_dec = Decryptor {
            key: ObjectKey::from_slice(&base_16)?.bytes,
            key_len: 16,
            stream_cipher: Cipher::Aes,
            string_cipher: Cipher::Aes,
            revision: 4,
        };
        let aes128_key = aes128_dec.object_key(Cipher::Aes, reference)?;
        let iv = [0x5A_u8; 16];
        let mut aes128_blocks = plaintext.clone();
        let pad = 16 - (aes128_blocks.len() % 16);
        aes128_blocks.extend(std::iter::repeat_n(pad as u8, pad));
        encrypt_aes_cbc_no_padding_in_place(aes128_key.as_slice(), &iv, &mut aes128_blocks)?;
        let mut aes128_ct = iv.to_vec();
        aes128_ct.extend_from_slice(&aes128_blocks);
        let mut aes128_out = Vec::new();
        aes128_dec
            .decrypt_stream_reader(reference, SingleByteReader(&aes128_ct))?
            .read_to_end(&mut aes128_out)?;
        assert_eq!(aes128_out, plaintext);

        let base_32 = [0x73_u8; 32];
        let aes256_dec = Decryptor {
            key: base_32,
            key_len: 32,
            stream_cipher: Cipher::Aes,
            string_cipher: Cipher::Aes,
            revision: 6,
        };
        let cipher256 = aes::Aes256::new_from_slice(&base_32)?;
        let mut aes256_ct = iv.to_vec();
        let mut prev = iv;
        for chunk in aes128_blocks_for_test(&plaintext).chunks_exact(16) {
            let mut block = [0_u8; 16];
            for (dst, (p, c)) in block.iter_mut().zip(chunk.iter().zip(prev.iter())) {
                *dst = p ^ c;
            }
            let mut arr = Array::from(block);
            cipher256.encrypt_block(&mut arr);
            prev.copy_from_slice(&arr);
            aes256_ct.extend_from_slice(&arr);
        }
        let mut aes256_out = Vec::new();
        aes256_dec
            .decrypt_stream_reader(reference, SingleByteReader(&aes256_ct))?
            .read_to_end(&mut aes256_out)?;
        assert_eq!(aes256_out, plaintext);

        let mut bad_blocks = vec![0x01_u8; 16];
        bad_blocks[15] = 0x05;
        encrypt_aes_cbc_no_padding_in_place(aes128_key.as_slice(), &iv, &mut bad_blocks)?;
        let mut bad_ct = iv.to_vec();
        bad_ct.extend_from_slice(&bad_blocks);
        let mut bad_out = Vec::new();
        assert!(
            aes128_dec
                .decrypt_stream_reader(reference, SingleByteReader(&bad_ct))?
                .read_to_end(&mut bad_out)
                .is_err()
        );
        Ok(())
    }

    fn aes128_blocks_for_test(plaintext: &[u8]) -> Vec<u8> {
        let mut out = plaintext.to_vec();
        let pad = 16 - (out.len() % 16);
        out.extend(std::iter::repeat_n(pad as u8, pad));
        out
    }
}
