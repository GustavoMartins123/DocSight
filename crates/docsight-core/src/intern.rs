use crate::DocsightError;
use crate::hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::hash::Hasher;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Symbol(pub u32);

#[derive(Clone, Debug)]
pub struct StringInterner {
    arena: String,
    offsets: Vec<usize>,
    buckets: FxHashMap<u64, SmallVec<[Symbol; 1]>>,
}

impl Default for StringInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl StringInterner {
    pub fn new() -> Self {
        Self {
            arena: String::new(),
            offsets: vec![0],
            buckets: FxHashMap::default(),
        }
    }

    pub fn try_intern(&mut self, text: &str) -> Result<Symbol, DocsightError> {
        let hash = hash_str(text);
        if let Some(bucket) = self.buckets.get(&hash) {
            for &symbol in bucket {
                if self.resolve(symbol) == Some(text) {
                    return Ok(symbol);
                }
            }
        }
        let next_index = self.offsets.len().saturating_sub(1);
        let id = u32::try_from(next_index).map_err(|_| DocsightError::ResourceLimit {
            resource: "interned strings".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
        self.arena.push_str(text);
        self.offsets.push(self.arena.len());
        let symbol = Symbol(id);
        self.buckets.entry(hash).or_default().push(symbol);
        Ok(symbol)
    }

    pub fn get(&self, text: &str) -> Option<Symbol> {
        let hash = hash_str(text);
        let bucket = self.buckets.get(&hash)?;
        bucket
            .iter()
            .copied()
            .find(|&symbol| self.resolve(symbol) == Some(text))
    }

    pub fn resolve(&self, symbol: Symbol) -> Option<&str> {
        let index = usize::try_from(symbol.0).ok()?;
        let start = *self.offsets.get(index)?;
        let end = *self.offsets.get(index.checked_add(1)?)?;
        self.arena.get(start..end)
    }

    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(text.as_bytes());
    hasher.write_u8(0xff);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::{StringInterner, Symbol};
    use crate::DocsightError;

    #[test]
    fn deduplicates_strings_deterministically() -> Result<(), DocsightError> {
        let mut interner = StringInterner::new();
        assert!(interner.is_empty());
        let first = interner.try_intern("Helvetica")?;
        let second = interner.try_intern("Times-Roman")?;
        let duplicate = interner.try_intern("Helvetica")?;
        let empty = interner.try_intern("")?;
        assert_eq!(first, Symbol(0));
        assert_eq!(second, Symbol(1));
        assert_eq!(duplicate, first);
        assert_eq!(empty, Symbol(2));
        assert_eq!(interner.len(), 3);
        assert_eq!(interner.get("Helvetica"), Some(first));
        assert_eq!(interner.get("Missing"), None);
        assert_eq!(interner.resolve(first), Some("Helvetica"));
        assert_eq!(interner.resolve(second), Some("Times-Roman"));
        assert_eq!(interner.resolve(empty), Some(""));
        assert_eq!(interner.resolve(Symbol(99)), None);
        Ok(())
    }
}
