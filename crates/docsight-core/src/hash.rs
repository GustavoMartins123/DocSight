use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    fn add_to_hash(&mut self, value: u64) {
        self.hash = (self.hash.rotate_left(5) ^ value).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.hash
    }

    fn write(&mut self, mut bytes: &[u8]) {
        while let Some(chunk) = bytes.get(..8) {
            let mut word = [0_u8; 8];
            word.copy_from_slice(chunk);
            self.add_to_hash(u64::from_le_bytes(word));
            bytes = &bytes[8..];
        }
        if let Some(chunk) = bytes.get(..4) {
            let mut word = [0_u8; 4];
            word.copy_from_slice(chunk);
            self.add_to_hash(u64::from(u32::from_le_bytes(word)));
            bytes = &bytes[4..];
        }
        if let Some(chunk) = bytes.get(..2) {
            let mut word = [0_u8; 2];
            word.copy_from_slice(chunk);
            self.add_to_hash(u64::from(u16::from_le_bytes(word)));
            bytes = &bytes[2..];
        }
        if let Some(&byte) = bytes.first() {
            self.add_to_hash(u64::from(byte));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.add_to_hash(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.add_to_hash(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.add_to_hash(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.add_to_hash(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.add_to_hash(value as u64);
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<T> = HashSet<T, FxBuildHasher>;
