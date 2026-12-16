//! The pool page: a sealed page the publisher writes and every reader maps read-only. Safe code
//! over [`Mem`], so a model checker can run it.
//!
//! | Word | Holds |
//! | --- | --- |
//! | 0 | Magic: `SHMPOOL1` |
//! | 1 | Layout: [`LAYOUT`]. A reader of another layout refuses the page with [`RingError::Layout`] |
//! | 2 | Generation (low 32 bits), buffers (high 32 bits) |
//! | 3 to 7 | Reserved, zero |
//! | 8 | Tickets: one word per buffer, `uses << 1 | taken back` |
//! | 8 + buffers | Cut-off: one word per reader slot, nonzero once that reader is cut off |
//!
//! A buffer's ticket is even while the buffer is free or published, and odd from the moment the
//! publisher starts taking it back until it is free again. `uses` counts how many frames the
//! buffer has been freed from. A frame's entry carries the even ticket it was published with, so
//! the frame can be held only while the ticket is still exactly that.

use std::sync::atomic::Ordering;

use shm_ring::{Mem, MemMut, RingError};

use crate::{BufferIndex, MAX_BUFFERS, MAX_READERS};

const MAGIC: u64 = u64::from_le_bytes(*b"SHMPOOL1");
/// The layout this build reads and writes. Layout 2 is the first pool page with a layout word (layout 1
/// was the magic and the shape alone, never published as a layout). Same rule as the ring's.
pub const LAYOUT: u64 = 2;
const W_MAGIC: usize = 0;
const W_LAYOUT: usize = 1;
const W_SHAPE: usize = 2;
const TICKETS_AT: usize = 8;

/// Bytes a pool page of `buffers` buffers needs.
#[must_use]
pub const fn bytes(buffers: u32) -> usize {
    (TICKETS_AT + buffers as usize + MAX_READERS as usize) * 8
}

/// Writes a fresh pool page into zeroed `mem`.
///
/// # Errors
///
/// [`RingError::Spec`] if there are no buffers, too many, or `mem` is too small.
pub fn format(mem: &impl MemMut, generation: u32, buffers: u32) -> Result<(), RingError> {
    if buffers == 0 || buffers > MAX_BUFFERS {
        return Err(RingError::Spec("a pool holds 1 to 1024 buffers"));
    }
    if mem.words() * 8 < bytes(buffers) {
        return Err(RingError::Spec("memory is smaller than the pool page"));
    }
    mem.store(
        W_SHAPE,
        u64::from(generation) | u64::from(buffers) << 32,
        Ordering::Relaxed,
    );
    mem.store(W_LAYOUT, LAYOUT, Ordering::Relaxed);
    mem.store(W_MAGIC, MAGIC, Ordering::Release);
    Ok(())
}

/// The shape of the pool page in `mem`: its generation and how many buffers it has.
///
/// # Errors
///
/// [`RingError::Malformed`] if `mem` doesn't hold a pool page that fits in it.
pub fn read(mem: &impl Mem) -> Result<(u32, u32), RingError> {
    if mem.words() <= TICKETS_AT {
        return Err(RingError::Malformed("not a pool page"));
    }
    // The layout is checked before anything else, as a ring's is: an old or new page is refused with
    // the value it holds and the one this build reads.
    let layout = mem.load(W_LAYOUT, Ordering::Relaxed);
    if layout != LAYOUT {
        return Err(RingError::Layout {
            what: "this pool page",
            found: layout,
            reads: LAYOUT,
        });
    }
    if mem.load(W_MAGIC, Ordering::Acquire) != MAGIC {
        return Err(RingError::Malformed("not a pool page"));
    }
    let shape = mem.load(W_SHAPE, Ordering::Relaxed);
    let (generation, buffers) = (shape as u32, (shape >> 32) as u32);
    if buffers == 0 || buffers > MAX_BUFFERS || mem.words() * 8 < bytes(buffers) {
        return Err(RingError::Malformed("pool page shape out of range"));
    }
    Ok((generation, buffers))
}

/// The ticket of `buffer`, which must be in the pool. Plain read: for the publisher, and for a
/// reader that only wants to know.
#[must_use]
pub fn ticket(mem: &impl Mem, buffer: BufferIndex) -> u64 {
    mem.load(TICKETS_AT + buffer.0 as usize, Ordering::Acquire)
}

/// Publisher: starts taking `buffer` back. After this no reader can newly hold the frame that
/// was in it; the caller then asks its [`Holders`](crate::Holders) whether someone already
/// does, and calls [`release`] once nobody does. Doing it again before then changes nothing.
pub fn retire<M: MemMut>(mem: &M, buffer: BufferIndex) {
    // Only the publisher writes tickets; Relaxed store + SeqCst fence gives the exact Dekker
    // ordering with `still()` without two back-to-back full barriers.
    let ticket = mem.load(TICKETS_AT + buffer.0 as usize, Ordering::Relaxed);
    if ticket & 1 == 0 {
        mem.store(
            TICKETS_AT + buffer.0 as usize,
            ticket | 1,
            Ordering::Relaxed,
        );
    }
    M::fence(Ordering::SeqCst);
}

/// Publisher: `buffer`, taken back and held by nobody, is free for its next frame. The fence after
/// the store orders it before whatever the caller writes into the buffer next: a reader that sees
/// those bytes sees this use end (see [`same_use`]).
pub fn release<M: MemMut>(mem: &M, buffer: BufferIndex) {
    let ticket = mem.load(TICKETS_AT + buffer.0 as usize, Ordering::Relaxed);
    if ticket & 1 == 1 {
        mem.store(
            TICKETS_AT + buffer.0 as usize,
            ticket.wrapping_add(1),
            Ordering::Release,
        );
        M::fence(Ordering::SeqCst);
    }
}

/// Which use of `buffer` this is: the same from when a frame is published in it until the
/// buffer is free again. What tells one hold of a buffer from the next.
#[must_use]
pub fn use_of(mem: &impl Mem, buffer: BufferIndex) -> u64 {
    ticket(mem, buffer) >> 1
}

/// Reader, after marking `buffer`: whether the frame published with `ticket` (the low half, as
/// an entry carries it) is still in it. The fence pairs with the one in [`retire`]: either the
/// publisher sees the mark, or this sees the new ticket.
pub fn still<M: Mem>(mem: &M, buffer: BufferIndex, ticket: u32) -> bool {
    M::fence(Ordering::SeqCst);
    mem.load(TICKETS_AT + buffer.0 as usize, Ordering::Relaxed) as u32 == ticket
}

/// Reader, after using the bytes of `buffer` that the frame published with `ticket` named: whether
/// the buffer is still in that use, so no frame has been published in it since.
///
/// It compares the use counter ([`use_of`]), not the whole ticket. [`retire`] moves the ticket's low
/// bit on every attempt to take a buffer back, and a publisher makes that attempt on each frame
/// while a reader holds the buffer, so the whole ticket moves under an honest reader. The counter
/// moves only on [`release`], which the publisher does before it writes the next frame into the
/// buffer. The fence pairs with the one in `release`, as `still` pairs with `retire`: a reader that
/// read the next frame's bytes sees the release. Counts are compared in 31 bits, the ticket's
/// width in an entry: a use counter that wraps there is not a reuse this check can tell.
pub fn same_use<M: Mem>(mem: &M, buffer: BufferIndex, ticket: u32) -> bool {
    M::fence(Ordering::SeqCst);
    let current = mem.load(TICKETS_AT + buffer.0 as usize, Ordering::Relaxed) >> 1;
    (current as u32) & (u32::MAX >> 1) == ticket >> 1
}

/// Why a reader was cut off: the nonzero value of its cut-off word.
pub mod cut {
    /// It held more buffers than its limit allows, counted at one instant.
    pub const HELD: u64 = 1;
    /// It held one buffer longer than its hold-time limit.
    pub const HOLD_TIME: u64 = 2;
    /// Its marks could not be counted at one instant for longer than its hold-time limit: it is
    /// stuck part way through a change.
    pub const UNCOUNTED: u64 = 3;
    /// Its liveness pipe hung up: the reader is gone.
    pub const HUNG_UP: u64 = 4;
    /// The service that gave it a slot released it.
    pub const RELEASED: u64 = 5;
}

/// Publisher: cuts reader `slot` off with `reason` (one of [`cut`]). It is told the next time it
/// looks, through the same word.
pub fn cut_off(mem: &impl MemMut, buffers: u32, slot: u32, reason: u64) {
    if slot < MAX_READERS {
        mem.store(
            TICKETS_AT + buffers as usize + slot as usize,
            reason.max(1),
            Ordering::Release,
        );
    }
}

/// Publisher: makes reader `slot` usable again, for the next subscriber given it.
pub fn clear_cut_off(mem: &impl MemMut, buffers: u32, slot: u32) {
    if slot < MAX_READERS {
        mem.store(
            TICKETS_AT + buffers as usize + slot as usize,
            0,
            Ordering::Release,
        );
    }
}

/// Reader: why reader `slot` has been cut off, a [`cut`] reason, or zero while it has not.
#[must_use]
pub fn cut_off_reason(mem: &impl Mem, buffers: u32, slot: u32) -> u64 {
    if slot < MAX_READERS {
        mem.load(
            TICKETS_AT + buffers as usize + slot as usize,
            Ordering::Acquire,
        )
    } else {
        0
    }
}

/// Reader: whether reader `slot` has been cut off.
#[must_use]
pub fn is_cut_off(mem: &impl Mem, buffers: u32, slot: u32) -> bool {
    cut_off_reason(mem, buffers, slot) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use shm_ring::Heap;

    /// The magic this page carried before the rename, as its 8 ASCII bytes.
    const RETIRED_MAGIC: [u8; 8] = [0x4f, 0x52, 0x49, 0x4f, 0x4e, 0x50, 0x4c, 0x31];

    #[test]
    fn a_pool_page_of_another_layout_is_refused_with_both_numbers() {
        let mem = Heap::new(bytes(4) / 8);
        format(&mem, 7, 4).expect("format");
        // A page as the layout-less build wrote it: the shape where the layout now is, and no layout
        // word after the magic.
        mem.store(W_LAYOUT, u64::from(7u32) | 4 << 32, Ordering::Relaxed);
        assert!(matches!(
            read(&mem),
            Err(RingError::Layout { what: "this pool page", found, reads: 2 }) if found == (u64::from(7u32) | 4 << 32)
        ));
        // A future layout is refused the same way.
        mem.store(W_LAYOUT, 3, Ordering::Relaxed);
        assert!(matches!(
            read(&mem),
            Err(RingError::Layout {
                what: "this pool page",
                found: 3,
                reads: 2
            })
        ));
        mem.store(W_LAYOUT, LAYOUT, Ordering::Relaxed);
        assert_eq!(read(&mem).expect("read"), (7, 4));
    }

    #[test]
    fn a_pool_page_with_the_retired_magic_is_refused() {
        let mem = Heap::new(bytes(4) / 8);
        format(&mem, 7, 4).expect("format");
        assert_eq!(read(&mem).expect("read"), (7, 4));
        mem.store(
            W_MAGIC,
            u64::from_le_bytes(RETIRED_MAGIC),
            Ordering::Release,
        );
        assert!(matches!(
            read(&mem),
            Err(RingError::Malformed("not a pool page"))
        ));
    }
}
