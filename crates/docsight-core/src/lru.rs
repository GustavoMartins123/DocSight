use crate::FxHashMap;
use std::borrow::Borrow;
use std::hash::Hash;

enum Slot<K, V> {
    Occupied(Node<K, V>),
    Vacant(Option<usize>),
}

struct Node<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

pub struct ByteLru<K, V> {
    slots: Vec<Slot<K, V>>,
    index: FxHashMap<K, usize>,
    free_head: Option<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    current_bytes: usize,
    max_bytes: usize,
    evictions: u64,
}

impl<K: Eq + Hash + Clone, V> ByteLru<K, V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            slots: Vec::new(),
            index: FxHashMap::default(),
            free_head: None,
            head: None,
            tail: None,
            current_bytes: 0,
            max_bytes,
            evictions: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.index.contains_key(key)
    }

    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &slot_idx = self.index.get(key)?;
        match self.slots.get(slot_idx)? {
            Slot::Occupied(node) => Some(&node.value),
            Slot::Vacant(_) => None,
        }
    }

    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let slot_idx = *self.index.get(key)?;
        self.move_to_front(slot_idx);
        match self.slots.get(slot_idx)? {
            Slot::Occupied(node) => Some(&node.value),
            Slot::Vacant(_) => None,
        }
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let slot_idx = self.index.remove(key)?;
        let node = self.unlink_and_free(slot_idx)?;
        self.current_bytes = self.current_bytes.saturating_sub(node.bytes);
        Some(node.value)
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.index.clear();
        self.free_head = None;
        self.head = None;
        self.tail = None;
        self.current_bytes = 0;
    }

    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        while self.current_bytes > self.max_bytes {
            if !self.evict_tail() {
                break;
            }
        }
    }

    pub fn insert(&mut self, key: K, value: V, entry_bytes: usize) -> bool {
        if let Some(slot_idx) = self.index.remove(&key)
            && let Some(old_node) = self.unlink_and_free(slot_idx)
        {
            self.current_bytes = self.current_bytes.saturating_sub(old_node.bytes);
        }
        if entry_bytes > self.max_bytes {
            return false;
        }
        while self
            .current_bytes
            .checked_add(entry_bytes)
            .is_none_or(|total| total > self.max_bytes)
        {
            if !self.evict_tail() {
                return false;
            }
        }
        let Some(next_bytes) = self.current_bytes.checked_add(entry_bytes) else {
            return false;
        };
        let slot_idx = self.alloc_slot(Node {
            key: key.clone(),
            value,
            bytes: entry_bytes,
            prev: None,
            next: self.head,
        });
        if let Some(head_idx) = self.head {
            if let Some(Slot::Occupied(head_node)) = self.slots.get_mut(head_idx) {
                head_node.prev = Some(slot_idx);
            }
        } else {
            self.tail = Some(slot_idx);
        }
        self.head = Some(slot_idx);
        self.index.insert(key, slot_idx);
        self.current_bytes = next_bytes;
        true
    }

    fn evict_tail(&mut self) -> bool {
        let Some(tail_idx) = self.tail else {
            return false;
        };
        let Some(node) = self.unlink_and_free(tail_idx) else {
            return false;
        };
        self.index.remove(&node.key);
        self.current_bytes = self.current_bytes.saturating_sub(node.bytes);
        self.evictions = self.evictions.saturating_add(1);
        true
    }

    fn move_to_front(&mut self, slot_idx: usize) {
        if self.head == Some(slot_idx) {
            return;
        }
        let (prev, next) = match self.slots.get(slot_idx) {
            Some(Slot::Occupied(node)) => (node.prev, node.next),
            _ => return,
        };
        if let Some(prev_idx) = prev
            && let Some(Slot::Occupied(prev_node)) = self.slots.get_mut(prev_idx)
        {
            prev_node.next = next;
        }
        if let Some(next_idx) = next {
            if let Some(Slot::Occupied(next_node)) = self.slots.get_mut(next_idx) {
                next_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        let old_head = self.head;
        if let Some(head_idx) = old_head
            && let Some(Slot::Occupied(head_node)) = self.slots.get_mut(head_idx)
        {
            head_node.prev = Some(slot_idx);
        }
        if let Some(Slot::Occupied(node)) = self.slots.get_mut(slot_idx) {
            node.prev = None;
            node.next = old_head;
        }
        self.head = Some(slot_idx);
        if self.tail.is_none() {
            self.tail = Some(slot_idx);
        }
    }

    fn unlink_and_free(&mut self, slot_idx: usize) -> Option<Node<K, V>> {
        let slot = self.slots.get_mut(slot_idx)?;
        let old = std::mem::replace(slot, Slot::Vacant(self.free_head));
        let node = match old {
            Slot::Occupied(node) => node,
            Slot::Vacant(next_free) => {
                *slot = Slot::Vacant(next_free);
                return None;
            }
        };
        self.free_head = Some(slot_idx);
        if let Some(prev_idx) = node.prev {
            if let Some(Slot::Occupied(prev_node)) = self.slots.get_mut(prev_idx) {
                prev_node.next = node.next;
            }
        } else {
            self.head = node.next;
        }
        if let Some(next_idx) = node.next {
            if let Some(Slot::Occupied(next_node)) = self.slots.get_mut(next_idx) {
                next_node.prev = node.prev;
            }
        } else {
            self.tail = node.prev;
        }
        Some(node)
    }

    fn alloc_slot(&mut self, node: Node<K, V>) -> usize {
        if let Some(slot_idx) = self.free_head {
            let next_free = match self.slots.get(slot_idx) {
                Some(Slot::Vacant(next)) => *next,
                _ => None,
            };
            self.free_head = next_free;
            if let Some(slot) = self.slots.get_mut(slot_idx) {
                *slot = Slot::Occupied(node);
            }
            slot_idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Slot::Occupied(node));
            idx
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ByteLru;

    #[test]
    fn evicts_least_recently_used_and_tracks_bytes_deterministically() {
        let mut cache = ByteLru::new(100);
        assert!(cache.is_empty());
        assert!(cache.insert("a", 1_u32, 40));
        assert!(cache.insert("b", 2_u32, 40));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), 80);
        assert_eq!(cache.evictions(), 0);

        assert_eq!(cache.get(&"a"), Some(&1));
        assert!(cache.insert("c", 3_u32, 40));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), 80);
        assert_eq!(cache.evictions(), 1);
        assert!(!cache.contains_key(&"b"));
        assert_eq!(cache.peek(&"a"), Some(&1));
        assert_eq!(cache.peek(&"c"), Some(&3));

        assert!(cache.insert("d", 4_u32, 100));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.current_bytes(), 100);
        assert_eq!(cache.evictions(), 3);
        assert_eq!(cache.peek(&"d"), Some(&4));
    }

    #[test]
    fn oversized_entry_bypasses_cache_without_corrupting_existing_entries() {
        let mut cache = ByteLru::new(64);
        assert!(cache.insert("k1", 10_u32, 32));
        assert!(cache.insert("k2", 20_u32, 32));
        assert!(!cache.insert("big", 99_u32, 65));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), 64);
        assert_eq!(cache.evictions(), 0);
        assert_eq!(cache.peek(&"k1"), Some(&10));
        assert_eq!(cache.peek(&"k2"), Some(&20));

        assert!(!cache.insert("k1", 11_u32, 100));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.current_bytes(), 32);
        assert!(!cache.contains_key(&"k1"));
        assert_eq!(cache.peek(&"k2"), Some(&20));
    }

    #[test]
    fn zero_capacity_and_resize_preserve_invariant() {
        let mut zero = ByteLru::new(0);
        assert!(!zero.insert("a", 1_u32, 1));
        assert_eq!(zero.len(), 0);
        assert_eq!(zero.current_bytes(), 0);
        assert_eq!(zero.max_bytes(), 0);
        assert!(zero.insert("empty", 2_u32, 0));
        assert_eq!(zero.len(), 1);
        assert_eq!(zero.current_bytes(), 0);

        let mut cache = ByteLru::new(90);
        assert!(cache.insert(1_u32, "one", 30));
        assert!(cache.insert(2_u32, "two", 30));
        assert!(cache.insert(3_u32, "three", 30));
        cache.set_max_bytes(50);
        assert_eq!(cache.max_bytes(), 50);
        assert_eq!(cache.current_bytes(), 30);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.evictions(), 2);
        assert_eq!(cache.peek(&3), Some(&"three"));

        assert!(!cache.insert(4_u32, "huge", usize::MAX));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.current_bytes(), 30);

        assert_eq!(cache.remove(&3), Some("three"));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.current_bytes(), 0);
    }

    #[test]
    fn overwrite_and_freelist_reuse_stay_consistent() {
        let mut cache = ByteLru::new(100);
        for round in 0..20_u32 {
            assert!(cache.insert(round % 4, round, 25));
            assert!(cache.current_bytes() <= cache.max_bytes());
        }
        assert!(cache.insert(1, 999, 50));
        assert_eq!(cache.get(&1), Some(&999));
        assert!(cache.current_bytes() <= cache.max_bytes());
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.current_bytes(), 100);
    }
}
