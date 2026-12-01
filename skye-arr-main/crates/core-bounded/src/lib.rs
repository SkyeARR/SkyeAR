//! Reusable bounded collections with deterministic eviction and explicit snapshot restoration.

#![forbid(unsafe_code)]

use std::collections::{HashSet, VecDeque};
use std::hash::Hash;
use thiserror::Error;

/// Errors returned when constructing or restoring bounded collections.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum BoundedError {
    /// Snapshot contained more elements than the collection's capacity.
    #[error("snapshot length {actual} exceeds capacity {capacity}")]
    CapacityExceeded {
        /// Configured collection capacity.
        capacity: usize,
        /// Number of elements in the snapshot.
        actual: usize,
    },
    /// Collection capacity must be non-zero.
    #[error("bounded collection capacity must be greater than zero")]
    ZeroCapacity,
}

/// Fixed-capacity double-ended queue that evicts the oldest element when full.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundedDeque<T, const N: usize> {
    inner: VecDeque<T>,
}

impl<T, const N: usize> Default for BoundedDeque<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> BoundedDeque<T, N> {
    /// Creates an empty `BoundedDeque` with capacity `N`.
    pub fn new() -> Self {
        Self {
            inner: VecDeque::with_capacity(N),
        }
    }

    /// Returns the fixed capacity `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Returns the number of elements currently stored.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the deque contains no elements.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Pushes `value` to the back, returning the evicted oldest element if at capacity.
    pub fn push_back(&mut self, value: T) -> Option<T> {
        if N == 0 {
            return Some(value);
        }
        let evicted = if self.inner.len() == N {
            self.inner.pop_front()
        } else {
            None
        };
        self.inner.push_back(value);
        evicted
    }

    /// Iterates over elements from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.inner.iter()
    }

    /// Restores from a snapshot, rejecting snapshots larger than `N`.
    pub fn restore(items: Vec<T>) -> Result<Self, BoundedError> {
        if items.len() > N {
            return Err(BoundedError::CapacityExceeded {
                capacity: N,
                actual: items.len(),
            });
        }
        Ok(Self {
            inner: VecDeque::from(items),
        })
    }

    /// Restores from a snapshot, keeping only the newest `N` items.
    pub fn restore_truncated(items: Vec<T>) -> Self {
        let mut deque = Self::new();
        for item in items {
            let _ = deque.push_back(item);
        }
        deque
    }
}

/// Bounded insertion-ordered set that evicts the oldest member when full.
#[derive(Clone, Debug)]
pub struct BoundedSet<T> {
    set: HashSet<T>,
    order: VecDeque<T>,
    capacity: usize,
}

impl<T: Eq + Hash + Clone> BoundedSet<T> {
    /// Creates an empty `BoundedSet` with the given non-zero `capacity`.
    pub fn new(capacity: usize) -> Result<Self, BoundedError> {
        if capacity == 0 {
            return Err(BoundedError::ZeroCapacity);
        }
        Ok(Self {
            set: HashSet::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        })
    }

    /// Returns the configured capacity.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of elements currently stored.
    pub fn len(&self) -> usize {
        self.set.len()
    }

    /// Returns `true` if the set contains no elements.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Returns `true` if `value` is present in the set.
    pub fn contains(&self, value: &T) -> bool {
        self.set.contains(value)
    }

    /// Inserts `value`, returning `true` if it was newly inserted.
    /// Evicts the oldest element if the set is at capacity.
    pub fn insert(&mut self, value: T) -> bool {
        if self.set.contains(&value) {
            return false;
        }
        if self.set.len() == self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.order.push_back(value.clone());
        self.set.insert(value)
    }

    /// Iterates over elements in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.order.iter()
    }

    /// Restores from a snapshot, rejecting snapshots larger than `capacity`.
    pub fn restore(items: Vec<T>, capacity: usize) -> Result<Self, BoundedError> {
        if capacity == 0 {
            return Err(BoundedError::ZeroCapacity);
        }
        if items.len() > capacity {
            return Err(BoundedError::CapacityExceeded {
                capacity,
                actual: items.len(),
            });
        }
        let mut set = Self::new(capacity)?;
        for item in items {
            let _ = set.insert(item);
        }
        Ok(set)
    }

    /// Restores from a snapshot, keeping only the newest `capacity` unique items.
    pub fn restore_truncated(items: Vec<T>, capacity: usize) -> Result<Self, BoundedError> {
        let mut set = Self::new(capacity)?;
        for item in items {
            let _ = set.insert(item);
        }
        Ok(set)
    }
}

/// Fixed-size stack-allocated ring buffer with deterministic overwrite.
#[derive(Debug)]
pub struct Ring<T, const N: usize> {
    values: [Option<T>; N],
    head: usize,
    len: usize,
}

impl<T, const N: usize> Default for Ring<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Ring<T, N> {
    /// Creates an empty `Ring` of capacity `N`.
    pub fn new() -> Self {
        Self {
            values: std::array::from_fn(|_| None),
            head: 0,
            len: 0,
        }
    }

    /// Returns the fixed capacity `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Returns the number of elements currently stored.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the ring contains no elements.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pushes `value` into the ring, returning any overwritten oldest element.
    pub fn push(&mut self, value: T) -> Option<T> {
        if N == 0 {
            return Some(value);
        }
        if self.len < N {
            let idx = (self.head + self.len) % N;
            self.values[idx] = Some(value);
            self.len += 1;
            None
        } else {
            let evicted = self.values[self.head].replace(value);
            self.head = (self.head + 1) % N;
            evicted
        }
    }

    /// Iterates over elements from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len).filter_map(move |offset| {
            let idx = (self.head + offset) % N;
            self.values[idx].as_ref()
        })
    }

    /// Restores from a snapshot, rejecting snapshots larger than `N`.
    pub fn restore(items: Vec<T>) -> Result<Self, BoundedError> {
        if items.len() > N {
            return Err(BoundedError::CapacityExceeded {
                capacity: N,
                actual: items.len(),
            });
        }
        let mut ring = Self::new();
        for item in items {
            let _ = ring.push(item);
        }
        Ok(ring)
    }

    /// Restores from a snapshot, keeping only the newest `N` items.
    pub fn restore_truncated(items: Vec<T>) -> Self {
        let mut ring = Self::new();
        for item in items {
            let _ = ring.push(item);
        }
        ring
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn bounded_deque_evicts_and_rejects_oversized_restore() {
        let mut deque: BoundedDeque<u32, 2> = BoundedDeque::new();
        assert_eq!(deque.push_back(1), None);
        assert_eq!(deque.push_back(2), None);
        assert_eq!(deque.push_back(3), Some(1));
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), vec![2, 3]);

        assert!(matches!(
            BoundedDeque::<u32, 2>::restore(vec![1, 2, 3]),
            Err(BoundedError::CapacityExceeded {
                capacity: 2,
                actual: 3
            })
        ));
        let truncated = BoundedDeque::<u32, 2>::restore_truncated(vec![1, 2, 3]);
        assert_eq!(truncated.iter().copied().collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn bounded_set_evicts_oldest_on_capacity() {
        let mut set = BoundedSet::new(2).unwrap();
        assert!(set.insert("a"));
        assert!(!set.insert("a"));
        assert!(set.insert("b"));
        assert!(set.insert("c"));
        assert!(!set.contains(&"a"));
        assert!(set.contains(&"b"));
        assert!(set.contains(&"c"));
    }

    #[test]
    fn ring_preserves_order_after_wraparound() {
        let mut ring: Ring<u32, 3> = Ring::new();
        assert_eq!(ring.push(10), None);
        assert_eq!(ring.push(20), None);
        assert_eq!(ring.push(30), None);
        assert_eq!(ring.push(40), Some(10));
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![20, 30, 40]);
    }
}
