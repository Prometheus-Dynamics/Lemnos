//! The memory a ring lives in: an array of 64-bit words, every access atomic.
//!
//! Atomic words are what make a reader racing the writer defined behaviour instead of a data
//! race. The orderings carry the algorithm; see `shm/README.md`, "Why a reader never sees a torn
//! sample".

use std::sync::atomic::{AtomicU64, Ordering};

/// Readable ring memory. An index past the end reads as zero: a reader never faults on a bad
/// index, it just fails the check that follows.
pub trait Mem {
    /// How many words there are.
    fn words(&self) -> usize;
    /// Reads word `index`.
    fn load(&self, index: usize, order: Ordering) -> u64;
    /// Reads `dst.len()` payload bytes starting at word `start` with relaxed ordering.
    #[inline]
    fn load_bytes(&self, start: usize, dst: &mut [u8]) {
        let mut word_at = start;
        let (words, rest) = dst.as_chunks_mut::<8>();
        for word in words {
            *word = self.load(word_at, Ordering::Relaxed).to_le_bytes();
            word_at += 1;
        }
        if !rest.is_empty() {
            let bytes = self.load(word_at, Ordering::Relaxed).to_le_bytes();
            rest.copy_from_slice(&bytes[..rest.len()]);
        }
    }
    /// A memory fence. A model checker replaces this with its own.
    fn fence(order: Ordering) {
        std::sync::atomic::fence(order);
    }
}

/// Writable ring memory. A store past the end does nothing.
pub trait MemMut: Mem {
    /// Writes word `index`.
    fn store(&self, index: usize, value: u64, order: Ordering);
    /// Writes `src` payload bytes starting at word `start` with relaxed ordering.
    #[inline]
    fn store_bytes(&self, start: usize, src: &[u8]) {
        let mut word_at = start;
        let (words, rest) = src.as_chunks::<8>();
        for word in words {
            self.store(word_at, u64::from_le_bytes(*word), Ordering::Relaxed);
            word_at += 1;
        }
        if !rest.is_empty() {
            let mut bytes = [0_u8; 8];
            bytes[..rest.len()].copy_from_slice(rest);
            self.store(word_at, u64::from_le_bytes(bytes), Ordering::Relaxed);
        }
    }
}

/// Ring memory on the heap, for tests and for a ring that never leaves its process.
#[derive(Debug)]
pub struct Heap(Box<[AtomicU64]>);

impl Heap {
    /// `words` zeroed words.
    #[must_use]
    pub fn new(words: usize) -> Self {
        Self((0..words).map(|_| AtomicU64::new(0)).collect())
    }
}

impl Mem for Heap {
    #[inline]
    fn words(&self) -> usize {
        self.0.len()
    }

    #[inline]
    fn load(&self, index: usize, order: Ordering) -> u64 {
        self.0.get(index).map_or(0, |word| word.load(order))
    }

    #[inline]
    fn load_bytes(&self, start: usize, dst: &mut [u8]) {
        load_slice_bytes(&self.0, start, dst);
    }
}

impl MemMut for Heap {
    #[inline]
    fn store(&self, index: usize, value: u64, order: Ordering) {
        if let Some(word) = self.0.get(index) {
            word.store(value, order);
        }
    }

    #[inline]
    fn store_bytes(&self, start: usize, src: &[u8]) {
        store_slice_bytes(&self.0, start, src);
    }
}

/// Copies `dst.len()` bytes out of `slice[start..]` using relaxed atomic loads with one bounds check.
#[inline]
pub(crate) fn load_slice_bytes(slice: &[AtomicU64], start: usize, dst: &mut [u8]) {
    let (words, rest) = dst.as_chunks_mut::<8>();
    let needed = words.len() + usize::from(!rest.is_empty());
    let Some(end) = start.checked_add(needed) else {
        dst.fill(0);
        return;
    };
    if let Some(src) = slice.get(start..end) {
        let word_count = words.len();
        for (dst_word, src_word) in words.iter_mut().zip(&src[..word_count]) {
            *dst_word = src_word.load(Ordering::Relaxed).to_le_bytes();
        }
        if !rest.is_empty() {
            let bytes = src[word_count].load(Ordering::Relaxed).to_le_bytes();
            rest.copy_from_slice(&bytes[..rest.len()]);
        }
    } else {
        let mut word_at = start;
        for word in words {
            *word = slice
                .get(word_at)
                .map_or(0, |w| w.load(Ordering::Relaxed))
                .to_le_bytes();
            word_at += 1;
        }
        if !rest.is_empty() {
            let bytes = slice
                .get(word_at)
                .map_or(0, |w| w.load(Ordering::Relaxed))
                .to_le_bytes();
            rest.copy_from_slice(&bytes[..rest.len()]);
        }
    }
}

/// Copies `src` bytes into `slice[start..]` using relaxed atomic stores with one bounds check.
#[inline]
pub(crate) fn store_slice_bytes(slice: &[AtomicU64], start: usize, src: &[u8]) {
    let (words, rest) = src.as_chunks::<8>();
    let needed = words.len() + usize::from(!rest.is_empty());
    let Some(end) = start.checked_add(needed) else {
        return;
    };
    if let Some(dst) = slice.get(start..end) {
        for (dst_word, src_word) in dst[..words.len()].iter().zip(words) {
            dst_word.store(u64::from_le_bytes(*src_word), Ordering::Relaxed);
        }
        if !rest.is_empty() {
            let mut bytes = [0_u8; 8];
            bytes[..rest.len()].copy_from_slice(rest);
            dst[words.len()].store(u64::from_le_bytes(bytes), Ordering::Relaxed);
        }
    } else {
        let mut word_at = start;
        for word in words {
            if let Some(dst_word) = slice.get(word_at) {
                dst_word.store(u64::from_le_bytes(*word), Ordering::Relaxed);
            }
            word_at += 1;
        }
        if !rest.is_empty()
            && let Some(dst_word) = slice.get(word_at)
        {
            let mut bytes = [0_u8; 8];
            bytes[..rest.len()].copy_from_slice(rest);
            dst_word.store(u64::from_le_bytes(bytes), Ordering::Relaxed);
        }
    }
}

impl<M: Mem> Mem for &M {
    #[inline]
    fn words(&self) -> usize {
        (**self).words()
    }

    #[inline]
    fn load(&self, index: usize, order: Ordering) -> u64 {
        (**self).load(index, order)
    }

    #[inline]
    fn load_bytes(&self, start: usize, dst: &mut [u8]) {
        (**self).load_bytes(start, dst);
    }

    #[inline]
    fn fence(order: Ordering) {
        M::fence(order);
    }
}

impl<M: MemMut> MemMut for &M {
    #[inline]
    fn store(&self, index: usize, value: u64, order: Ordering) {
        (**self).store(index, value, order);
    }

    #[inline]
    fn store_bytes(&self, start: usize, src: &[u8]) {
        (**self).store_bytes(start, src);
    }
}

impl<M: Mem> Mem for std::sync::Arc<M> {
    #[inline]
    fn words(&self) -> usize {
        (**self).words()
    }

    #[inline]
    fn load(&self, index: usize, order: Ordering) -> u64 {
        (**self).load(index, order)
    }

    #[inline]
    fn load_bytes(&self, start: usize, dst: &mut [u8]) {
        (**self).load_bytes(start, dst);
    }

    #[inline]
    fn fence(order: Ordering) {
        M::fence(order);
    }
}

impl<M: MemMut> MemMut for std::sync::Arc<M> {
    #[inline]
    fn store(&self, index: usize, value: u64, order: Ordering) {
        (**self).store(index, value, order);
    }

    #[inline]
    fn store_bytes(&self, start: usize, src: &[u8]) {
        (**self).store_bytes(start, src);
    }
}
