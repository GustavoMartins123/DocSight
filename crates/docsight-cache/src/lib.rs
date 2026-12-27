mod entry;
mod key;
mod manifest;
mod store;

pub use entry::{
    ENTRY_FORMAT_VERSION, ENTRY_MAGIC, EntryProducer, EntryRejection, decode_entry,
    decode_entry_from_reader, decode_untrusted_entry, decode_untrusted_entry_from_reader,
    encode_entry, encode_entry_to_file, verify_entry, verify_entry_from_reader,
};
pub use key::{CacheKey, EngineIdentity, cached_executable_sha256};
pub use store::{
    CacheClearReport, CacheConfig, CachePruneReport, CacheStats, CacheVerifyReport,
    DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES, DocumentCache, ENTRY_EXTENSION,
    EntryLookup, LEGACY_ENTRY_EXTENSION, Lookup, QuarantineReason, QuarantineRecord,
    SEARCH_SIDECAR_EXTENSION, SPATIAL_SIDECAR_EXTENSION, SidecarLookup, StoreOutcome,
};
