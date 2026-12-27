use crate::FxHashMap;
use crate::pressure::{EvictionParticipant, MemoryLedger, PinGuard};
use std::borrow::Borrow;
use std::hash::Hash;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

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

    pub fn trim_to_bytes(&mut self, target_bytes: usize) -> usize {
        let mut freed = 0_usize;
        while self.current_bytes > target_bytes {
            let Some(tail_idx) = self.tail else {
                break;
            };
            let bytes = match self.slots.get(tail_idx) {
                Some(Slot::Occupied(node)) => node.bytes,
                _ => break,
            };
            if !self.evict_tail() {
                break;
            }
            freed = freed.saturating_add(bytes);
        }
        freed
    }

    pub fn trim_to_fraction(&mut self, retain_fraction: f64) -> usize {
        let fraction = if retain_fraction.is_nan() {
            0.0
        } else {
            retain_fraction.clamp(0.0, 1.0)
        };
        let target = ((self.current_bytes as f64) * fraction).floor() as usize;
        self.trim_to_bytes(target)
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

impl<K: Eq + Hash + Clone, V: Clone> Clone for ByteLru<K, V> {
    fn clone(&self) -> Self {
        let slots = self
            .slots
            .iter()
            .map(|slot| match slot {
                Slot::Occupied(node) => Slot::Occupied(Node {
                    key: node.key.clone(),
                    value: node.value.clone(),
                    bytes: node.bytes,
                    prev: node.prev,
                    next: node.next,
                }),
                Slot::Vacant(next) => Slot::Vacant(*next),
            })
            .collect();
        Self {
            slots,
            index: self.index.clone(),
            free_head: self.free_head,
            head: self.head,
            tail: self.tail,
            current_bytes: self.current_bytes,
            max_bytes: self.max_bytes,
            evictions: self.evictions,
        }
    }
}

impl<K: Eq + Hash + Clone, V> std::fmt::Debug for ByteLru<K, V> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ByteLru")
            .field("len", &self.index.len())
            .field("current_bytes", &self.current_bytes)
            .field("max_bytes", &self.max_bytes)
            .field("evictions", &self.evictions)
            .finish()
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum SlruSegment {
    Probation,
    Protected,
}

struct SlruNode<K, V> {
    key: K,
    value: Arc<V>,
    bytes: usize,
    segment: SlruSegment,
    pin_count: usize,
    generation: u64,
    prev: Option<usize>,
    next: Option<usize>,
}

enum SlruSlot<K, V> {
    Occupied(SlruNode<K, V>),
    Vacant(Option<usize>),
}

struct SlruList {
    head: Option<usize>,
    tail: Option<usize>,
    bytes: usize,
}

impl SlruList {
    fn new() -> Self {
        Self {
            head: None,
            tail: None,
            bytes: 0,
        }
    }
}

struct SlruState<K, V> {
    slots: Vec<SlruSlot<K, V>>,
    index: FxHashMap<K, usize>,
    free_head: Option<usize>,
    probation: SlruList,
    protected: SlruList,
    soft_max_bytes: usize,
    protected_ratio: f64,
    next_generation: u64,
    evictions: u64,
    ledger: Option<MemoryLedger>,
}

impl<K: Eq + Hash + Clone, V> SlruState<K, V> {
    fn current_bytes(&self) -> usize {
        self.probation.bytes.saturating_add(self.protected.bytes)
    }

    fn protected_limit_bytes(&self) -> usize {
        ((self.soft_max_bytes as f64) * self.protected_ratio).floor() as usize
    }

    fn list_mut(&mut self, segment: SlruSegment) -> &mut SlruList {
        match segment {
            SlruSegment::Probation => &mut self.probation,
            SlruSegment::Protected => &mut self.protected,
        }
    }

    fn push_front(&mut self, slot_idx: usize, segment: SlruSegment) {
        let old_head = self.list_mut(segment).head;
        if let Some(head_idx) = old_head
            && let Some(SlruSlot::Occupied(head_node)) = self.slots.get_mut(head_idx)
        {
            head_node.prev = Some(slot_idx);
        }
        let entry_bytes = match self.slots.get_mut(slot_idx) {
            Some(SlruSlot::Occupied(node)) => {
                node.segment = segment;
                node.prev = None;
                node.next = old_head;
                node.bytes
            }
            _ => return,
        };
        let list = self.list_mut(segment);
        list.head = Some(slot_idx);
        if list.tail.is_none() {
            list.tail = Some(slot_idx);
        }
        list.bytes = list.bytes.saturating_add(entry_bytes);
    }

    fn unlink_from_list(&mut self, slot_idx: usize) -> Option<(SlruSegment, usize)> {
        let (segment, bytes, prev, next) = match self.slots.get(slot_idx) {
            Some(SlruSlot::Occupied(node)) => (node.segment, node.bytes, node.prev, node.next),
            _ => return None,
        };
        if let Some(prev_idx) = prev
            && let Some(SlruSlot::Occupied(prev_node)) = self.slots.get_mut(prev_idx)
        {
            prev_node.next = next;
        }
        if let Some(next_idx) = next
            && let Some(SlruSlot::Occupied(next_node)) = self.slots.get_mut(next_idx)
        {
            next_node.prev = prev;
        }
        let list = self.list_mut(segment);
        if list.head == Some(slot_idx) {
            list.head = next;
        }
        if list.tail == Some(slot_idx) {
            list.tail = prev;
        }
        list.bytes = list.bytes.saturating_sub(bytes);
        if let Some(SlruSlot::Occupied(node)) = self.slots.get_mut(slot_idx) {
            node.prev = None;
            node.next = None;
        }
        Some((segment, bytes))
    }

    fn move_to_protected_front(&mut self, slot_idx: usize) {
        let already_front = match self.slots.get(slot_idx) {
            Some(SlruSlot::Occupied(node)) => {
                node.segment == SlruSegment::Protected && self.protected.head == Some(slot_idx)
            }
            _ => return,
        };
        if already_front {
            return;
        }
        if self.unlink_from_list(slot_idx).is_some() {
            self.push_front(slot_idx, SlruSegment::Protected);
            self.rebalance_protected();
        }
    }

    fn rebalance_protected(&mut self) {
        let protected_limit = self.protected_limit_bytes();
        while self.protected.bytes > protected_limit {
            let Some(tail_idx) = self.protected.tail else {
                break;
            };
            if self.unlink_from_list(tail_idx).is_none() {
                break;
            }
            self.push_front(tail_idx, SlruSegment::Probation);
        }
    }

    fn find_unpinned_tail(&self, segment: SlruSegment) -> Option<usize> {
        let mut current = match segment {
            SlruSegment::Probation => self.probation.tail,
            SlruSegment::Protected => self.protected.tail,
        };
        while let Some(idx) = current {
            match self.slots.get(idx) {
                Some(SlruSlot::Occupied(node)) => {
                    if node.pin_count == 0 {
                        return Some(idx);
                    }
                    current = node.prev;
                }
                _ => return None,
            }
        }
        None
    }

    fn evict_slot(&mut self, slot_idx: usize) -> Option<usize> {
        let (_, bytes) = self.unlink_from_list(slot_idx)?;
        let slot = self.slots.get_mut(slot_idx)?;
        let old = std::mem::replace(slot, SlruSlot::Vacant(self.free_head));
        let node = match old {
            SlruSlot::Occupied(node) => node,
            SlruSlot::Vacant(next_free) => {
                *slot = SlruSlot::Vacant(next_free);
                return None;
            }
        };
        self.free_head = Some(slot_idx);
        self.index.remove(&node.key);
        self.evictions = self.evictions.saturating_add(1);
        if let Some(ledger) = &self.ledger {
            ledger.record_resident_sub(bytes);
        }
        Some(bytes)
    }

    fn evict_one_unpinned(&mut self) -> Option<usize> {
        let victim = self
            .find_unpinned_tail(SlruSegment::Probation)
            .or_else(|| self.find_unpinned_tail(SlruSegment::Protected))?;
        self.evict_slot(victim)
    }

    fn trim_to_bytes(&mut self, target_bytes: usize) -> usize {
        let mut freed = 0_usize;
        while self.current_bytes() > target_bytes {
            let Some(bytes) = self.evict_one_unpinned() else {
                break;
            };
            freed = freed.saturating_add(bytes);
        }
        freed
    }

    fn alloc_slot(&mut self, node: SlruNode<K, V>) -> usize {
        if let Some(slot_idx) = self.free_head {
            let next_free = match self.slots.get(slot_idx) {
                Some(SlruSlot::Vacant(next)) => *next,
                _ => None,
            };
            self.free_head = next_free;
            if let Some(slot) = self.slots.get_mut(slot_idx) {
                *slot = SlruSlot::Occupied(node);
            }
            slot_idx
        } else {
            let idx = self.slots.len();
            self.slots.push(SlruSlot::Occupied(node));
            idx
        }
    }

    fn next_gen(&mut self) -> u64 {
        let current = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        current
    }
}

pub struct SlruCache<K, V> {
    state: Arc<Mutex<SlruState<K, V>>>,
}

impl<K, V> Clone for SlruCache<K, V> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<K: Eq + Hash + Clone, V> SlruCache<K, V> {
    pub fn new(soft_max_bytes: usize) -> Self {
        Self::with_protected_ratio(soft_max_bytes, 0.8)
    }

    pub fn with_protected_ratio(soft_max_bytes: usize, protected_ratio: f64) -> Self {
        Self::build(soft_max_bytes, protected_ratio, None)
    }

    pub fn with_ledger(soft_max_bytes: usize, protected_ratio: f64, ledger: MemoryLedger) -> Self {
        Self::build(soft_max_bytes, protected_ratio, Some(ledger))
    }

    fn build(soft_max_bytes: usize, protected_ratio: f64, ledger: Option<MemoryLedger>) -> Self {
        Self {
            state: Arc::new(Mutex::new(SlruState {
                slots: Vec::new(),
                index: FxHashMap::default(),
                free_head: None,
                probation: SlruList::new(),
                protected: SlruList::new(),
                soft_max_bytes,
                protected_ratio: protected_ratio.clamp(0.0, 1.0),
                next_generation: 1,
                evictions: 0,
                ledger,
            })),
        }
    }

    pub fn insert_or_pin(&self, key: K, value: Arc<V>, entry_bytes: usize) -> SlruHandle<K, V> {
        let Ok(mut state) = self.state.lock() else {
            return SlruHandle::transient(value, entry_bytes, None);
        };
        if let Some(&slot_idx) = state.index.get(&key) {
            state.move_to_protected_front(slot_idx);
            let pinned = match state.slots.get_mut(slot_idx) {
                Some(SlruSlot::Occupied(node)) => {
                    node.pin_count = node.pin_count.saturating_add(1);
                    Some((node.generation, Arc::clone(&node.value), node.bytes))
                }
                _ => None,
            };
            if let Some((generation, existing_value, existing_bytes)) = pinned {
                let guard = state
                    .ledger
                    .as_ref()
                    .map(|ledger| ledger.pin_resident(existing_bytes));
                return SlruHandle {
                    state: Some(Arc::clone(&self.state)),
                    slot_idx,
                    generation,
                    value: existing_value,
                    bytes: existing_bytes,
                    transient: false,
                    _guard: guard,
                };
            }
        }
        if entry_bytes > state.soft_max_bytes {
            let guard = state
                .ledger
                .as_ref()
                .map(|ledger| ledger.pin_transient(entry_bytes));
            return SlruHandle::transient(value, entry_bytes, guard);
        }
        while state
            .current_bytes()
            .checked_add(entry_bytes)
            .is_none_or(|total| total > state.soft_max_bytes)
        {
            if state.evict_one_unpinned().is_none() {
                break;
            }
        }
        let generation = state.next_gen();
        let value_clone = Arc::clone(&value);
        let guard = state.ledger.as_ref().map(|ledger| {
            ledger.record_resident_add(entry_bytes);
            ledger.pin_resident(entry_bytes)
        });
        let slot_idx = state.alloc_slot(SlruNode {
            key: key.clone(),
            value,
            bytes: entry_bytes,
            segment: SlruSegment::Probation,
            pin_count: 1,
            generation,
            prev: None,
            next: None,
        });
        state.push_front(slot_idx, SlruSegment::Probation);
        state.index.insert(key, slot_idx);
        SlruHandle {
            state: Some(Arc::clone(&self.state)),
            slot_idx,
            generation,
            value: value_clone,
            bytes: entry_bytes,
            transient: false,
            _guard: guard,
        }
    }

    pub fn get_pinned<Q>(&self, key: &Q) -> Option<SlruHandle<K, V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let mut state = self.state.lock().ok()?;
        let slot_idx = *state.index.get(key)?;
        state.move_to_protected_front(slot_idx);
        let (generation, value, bytes) = match state.slots.get_mut(slot_idx)? {
            SlruSlot::Occupied(node) => {
                node.pin_count = node.pin_count.saturating_add(1);
                (node.generation, Arc::clone(&node.value), node.bytes)
            }
            SlruSlot::Vacant(_) => return None,
        };
        let guard = state
            .ledger
            .as_ref()
            .map(|ledger| ledger.pin_resident(bytes));
        Some(SlruHandle {
            state: Some(Arc::clone(&self.state)),
            slot_idx,
            generation,
            value,
            bytes,
            transient: false,
            _guard: guard,
        })
    }

    pub fn remove<Q>(&self, key: &Q) -> Option<Arc<V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let mut state = self.state.lock().ok()?;
        let slot_idx = state.index.remove(key)?;
        let (_, bytes) = state.unlink_from_list(slot_idx)?;
        let prev_free_head = state.free_head;
        let slot = state.slots.get_mut(slot_idx)?;
        let old = std::mem::replace(slot, SlruSlot::Vacant(prev_free_head));
        let node = match old {
            SlruSlot::Occupied(node) => node,
            SlruSlot::Vacant(next_free) => {
                *slot = SlruSlot::Vacant(next_free);
                return None;
            }
        };
        state.free_head = Some(slot_idx);
        if let Some(ledger) = &state.ledger {
            ledger.record_resident_sub(bytes);
        }
        Some(node.value)
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.state
            .lock()
            .ok()
            .is_some_and(|state| state.index.contains_key(key))
    }

    pub fn len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.index.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn resident_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.current_bytes())
            .unwrap_or(0)
    }

    pub fn protected_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.protected.bytes)
            .unwrap_or(0)
    }

    pub fn probation_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.probation.bytes)
            .unwrap_or(0)
    }

    pub fn evictions(&self) -> u64 {
        self.state.lock().map(|state| state.evictions).unwrap_or(0)
    }

    pub fn soft_max_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.soft_max_bytes)
            .unwrap_or(0)
    }

    pub fn set_soft_max_bytes(&self, soft_max_bytes: usize) -> usize {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        state.soft_max_bytes = soft_max_bytes;
        state.rebalance_protected();
        state.trim_to_bytes(soft_max_bytes)
    }

    pub fn trim_to_bytes(&self, target_bytes: usize) -> usize {
        self.state
            .lock()
            .map(|mut state| state.trim_to_bytes(target_bytes))
            .unwrap_or(0)
    }

    pub fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        let fraction = retain_fraction.clamp(0.0, 1.0);
        let target = ((state.current_bytes() as f64) * fraction).floor() as usize;
        state.trim_to_bytes(target)
    }

    pub fn clear_unpinned(&self) -> usize {
        self.trim_to_bytes(0)
    }
}

impl<K, V> EvictionParticipant for SlruCache<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn resident_bytes(&self) -> usize {
        SlruCache::resident_bytes(self)
    }

    fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
        SlruCache::trim_to_fraction(self, retain_fraction)
    }
}

pub struct SlruHandle<K: Eq + Hash + Clone, V> {
    state: Option<Arc<Mutex<SlruState<K, V>>>>,
    slot_idx: usize,
    generation: u64,
    value: Arc<V>,
    bytes: usize,
    transient: bool,
    _guard: Option<PinGuard>,
}

impl<K: Eq + Hash + Clone, V> SlruHandle<K, V> {
    fn transient(value: Arc<V>, bytes: usize, guard: Option<PinGuard>) -> Self {
        Self {
            state: None,
            slot_idx: 0,
            generation: 0,
            value,
            bytes,
            transient: true,
            _guard: guard,
        }
    }

    pub fn arc(&self) -> &Arc<V> {
        &self.value
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_transient(&self) -> bool {
        self.transient
    }
}

impl<K: Eq + Hash + Clone, V> Deref for SlruHandle<K, V> {
    type Target = V;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<K: Eq + Hash + Clone, V> Drop for SlruHandle<K, V> {
    fn drop(&mut self) {
        let Some(state_arc) = self.state.take() else {
            return;
        };
        if let Ok(mut state) = state_arc.lock()
            && let Some(SlruSlot::Occupied(node)) = state.slots.get_mut(self.slot_idx)
            && node.generation == self.generation
        {
            node.pin_count = node.pin_count.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod slru_tests {
    use super::SlruCache;
    use crate::pressure::MemoryLedger;
    use std::sync::Arc;

    #[test]
    fn slru_resists_sequential_scan_evicting_hot_protected_entries() {
        let cache = SlruCache::with_protected_ratio(100, 0.8);
        drop(cache.insert_or_pin("h1", Arc::new(1_u32), 40));
        drop(cache.insert_or_pin("h2", Arc::new(2_u32), 40));
        assert!(cache.get_pinned(&"h1").is_some());
        assert!(cache.get_pinned(&"h2").is_some());
        assert_eq!(cache.protected_bytes(), 80);

        for scan_idx in 0..50_u32 {
            let key = match scan_idx % 3 {
                0 => "s0",
                1 => "s1",
                _ => "s2",
            };
            drop(cache.insert_or_pin(key, Arc::new(scan_idx + 10), 10));
        }
        assert!(cache.contains_key(&"h1"));
        assert!(cache.contains_key(&"h2"));
        assert!(cache.resident_bytes() <= 100);
    }

    #[test]
    fn slru_protects_pinned_entries_and_serves_oversized_transiently() {
        let ledger = MemoryLedger::new();
        let cache = SlruCache::with_ledger(100, 0.8, ledger.clone());
        let pinned = cache.insert_or_pin("pinned", Arc::new(42_u32), 60);
        let unpinned = cache.insert_or_pin("drop_me", Arc::new(7_u32), 40);
        drop(unpinned);

        let freed = cache.trim_to_fraction(0.0);
        assert_eq!(freed, 40);
        assert!(cache.contains_key(&"pinned"));
        assert!(!cache.contains_key(&"drop_me"));
        assert_eq!(ledger.resident_bytes(), 60);
        assert_eq!(ledger.pinned_bytes(), 60);

        let oversized = cache.insert_or_pin("huge", Arc::new(999_u32), 500);
        assert!(oversized.is_transient());
        assert_eq!(*oversized, 999);
        assert_eq!(ledger.resident_bytes(), 560);
        assert_eq!(ledger.pinned_bytes(), 560);
        assert!(cache.contains_key(&"pinned"));
        assert!(!cache.contains_key(&"huge"));

        drop(oversized);
        assert_eq!(ledger.resident_bytes(), 60);
        assert_eq!(ledger.pinned_bytes(), 60);

        drop(pinned);
        assert_eq!(ledger.pinned_bytes(), 0);
        assert_eq!(cache.trim_to_fraction(0.0), 60);
        assert_eq!(ledger.resident_bytes(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn slru_inserts_even_when_all_existing_entries_are_pinned() {
        let cache = SlruCache::new(64);
        let first = cache.insert_or_pin(1_u32, Arc::new("one"), 40);
        let second = cache.insert_or_pin(2_u32, Arc::new("two"), 40);
        assert_eq!(*first, "one");
        assert_eq!(*second, "two");
        assert_eq!(cache.resident_bytes(), 80);
        assert_eq!(cache.evictions(), 0);

        drop(first);
        let freed = cache.trim_to_bytes(64);
        assert_eq!(freed, 40);
        assert!(!cache.contains_key(&1));
        assert!(cache.contains_key(&2));
    }
}
