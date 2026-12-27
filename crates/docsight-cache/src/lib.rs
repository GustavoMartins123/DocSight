mod artifact;
mod crypto;
mod entry;
mod key;
mod manifest;
mod store;

pub use artifact::{
    ARTIFACT_EXTENSION, ARTIFACT_FORMAT_VERSION, ARTIFACT_KEY_SCHEMA, ARTIFACT_MAGIC,
    ArtifactBucket, ArtifactCacheKey, ArtifactFileRecord, ArtifactHit,
    ENCRYPTED_ARTIFACT_EXTENSION, validate_artifact_member_name,
};
pub use crypto::{
    CIPHER_CHACHA20_POLY1305, DEFAULT_PBKDF2_ITERATIONS, ENCRYPTED_ENVELOPE_MAGIC,
    ENCRYPTED_ENVELOPE_VERSION, ENCRYPTION_KDF_ID, ENCRYPTION_META_MAGIC, ENCRYPTION_META_VERSION,
    EnvelopePurpose, KEY_LEN, NONCE_LEN, SALT_LEN, SecretBytes, TAG_LEN, aead_open, aead_seal,
    chacha20_block, constant_time_eq, hmac_sha256, pbkdf2_hmac_sha256, poly1305_key_gen,
    poly1305_mac, zeroize_slice,
};
pub use entry::{
    ENTRY_FORMAT_VERSION, ENTRY_MAGIC, EntryProducer, EntryRejection, decode_entry,
    decode_entry_from_reader, decode_untrusted_entry, decode_untrusted_entry_from_reader,
    encode_entry, encode_entry_to_file, verify_entry, verify_entry_from_reader,
};
pub use key::{CacheKey, EngineIdentity, cached_executable_sha256};
pub use store::{
    ArtifactLookup, CacheClearReport, CacheConfig, CachePruneReport, CacheStats, CacheVerifyReport,
    DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES, DocumentCache, ENCRYPTED_ENTRY_EXTENSION,
    ENCRYPTED_SEARCH_SIDECAR_EXTENSION, ENCRYPTED_SPATIAL_SIDECAR_EXTENSION, ENCRYPTION_META_FILE,
    ENTRY_EXTENSION, EntryLookup, LEGACY_ENTRY_EXTENSION, Lookup, QuarantineReason,
    QuarantineRecord, SEARCH_SIDECAR_EXTENSION, SPATIAL_SIDECAR_EXTENSION, SidecarLookup,
    StoreOutcome,
};
