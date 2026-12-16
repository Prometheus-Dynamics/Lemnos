//! NCM transfer blocks with 16-bit offsets (NTB16), as CDC NCM 1.0 section 3 defines them.
//!
//! A block is a header (`NTH16`, signature `NCMH`), one or more datagram pointer tables
//! (`NDP16`, signature `NCM0`, chained by their next index) and the datagrams the tables point
//! at. The host's blocks are not trusted: every offset and length is checked against the block
//! before a byte is read.

/// `NCMH`, the header's signature.
pub const NTH16_SIGNATURE: u32 = 0x484d_434e;
/// `NCM0`, the signature of a table without CRCs.
pub const NDP16_SIGNATURE: u32 = 0x304d_434e;
/// Bytes of the header.
pub const NTH16_LEN: usize = 12;
/// Bytes of the one-entry table [`write`] makes: the table's own 8 bytes, one entry and the
/// zero entry that ends the list.
const NDP16_ONE: usize = 16;
/// Where [`write`] puts the datagram: right after the header and the table.
pub const DATAGRAM_OFFSET: usize = NTH16_LEN + NDP16_ONE;
/// The most tables [`Datagrams`] follows in one block, against a chain that loops.
const MAX_TABLES: usize = 16;

fn u16_at(block: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(block.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(block: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(block.get(at..at + 4)?.try_into().ok()?))
}

/// Writes a block holding `frame` into `out`, numbered `sequence`, and returns its length. The
/// length is never a whole number of 64-byte packets (a byte of padding is added when it would
/// be), so the transfer ends with a short packet at either speed and needs no zero-length
/// packet. `None` when `out` is too small.
pub fn write(frame: &[u8], sequence: u16, out: &mut [u8]) -> Option<usize> {
    let mut len = DATAGRAM_OFFSET + frame.len();
    if len.is_multiple_of(64) {
        len += 1;
    }
    let block = out.get_mut(..len)?;
    let block_len = u16::try_from(len).ok()?;
    let frame_len = u16::try_from(frame.len()).ok()?;
    block[0..4].copy_from_slice(&NTH16_SIGNATURE.to_le_bytes());
    block[4..6].copy_from_slice(&(NTH16_LEN as u16).to_le_bytes());
    block[6..8].copy_from_slice(&sequence.to_le_bytes());
    block[8..10].copy_from_slice(&block_len.to_le_bytes());
    block[10..12].copy_from_slice(&(NTH16_LEN as u16).to_le_bytes());
    block[12..16].copy_from_slice(&NDP16_SIGNATURE.to_le_bytes());
    block[16..18].copy_from_slice(&(NDP16_ONE as u16).to_le_bytes());
    block[18..20].copy_from_slice(&0u16.to_le_bytes());
    block[20..22].copy_from_slice(&(DATAGRAM_OFFSET as u16).to_le_bytes());
    block[22..24].copy_from_slice(&frame_len.to_le_bytes());
    block[24..28].fill(0);
    block[DATAGRAM_OFFSET..DATAGRAM_OFFSET + frame.len()].copy_from_slice(frame);
    block[DATAGRAM_OFFSET + frame.len()..].fill(0);
    Some(len)
}

/// What the header of a block says, once the first bytes have come: the block's length, or why
/// the bytes are no block.
pub fn block_len(head: &[u8]) -> Result<Option<usize>, Malformed> {
    if head.len() < NTH16_LEN {
        return Ok(None);
    }
    if u32_at(head, 0) != Some(NTH16_SIGNATURE) {
        return Err(Malformed::Signature);
    }
    if u16_at(head, 4) != Some(NTH16_LEN as u16) {
        return Err(Malformed::Header);
    }
    let len = usize::from(u16_at(head, 8).ok_or(Malformed::Header)?);
    if len < NTH16_LEN {
        return Err(Malformed::Header);
    }
    Ok(Some(len))
}

/// Why a block was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    /// The header's or a table's signature is wrong.
    Signature,
    /// The header's lengths do not fit the block.
    Header,
    /// A table or a datagram reaches outside the block, or a table is misaligned or too short.
    Bounds,
}

/// The datagrams of one block, in order. Each is checked to lie inside the block; a table that
/// does not is the end of the walk, and [`Datagrams::malformed`] says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Datagrams {
    /// Where the table being read starts, and the entry to read next in it.
    table: usize,
    entry: usize,
    tables: usize,
    done: bool,
    malformed: Option<Malformed>,
}

impl Datagrams {
    /// The walk of `block`, which is whole (its length is the header's block length).
    pub fn new(block: &[u8]) -> Self {
        let mut walk = Self {
            table: 0,
            entry: 0,
            tables: 0,
            done: false,
            malformed: None,
        };
        match block_len(block) {
            Ok(Some(len)) if len == block.len() => {
                let first = u16_at(block, 10).map_or(0, usize::from);
                walk.enter(block, first);
            }
            Ok(_) => walk.stop(Malformed::Header),
            Err(why) => walk.stop(why),
        }
        walk
    }

    fn stop(&mut self, why: Malformed) {
        self.done = true;
        self.malformed = Some(why);
    }

    /// Starts reading the table at `at`.
    fn enter(&mut self, block: &[u8], at: usize) {
        self.tables += 1;
        if at < NTH16_LEN || !at.is_multiple_of(4) || self.tables > MAX_TABLES {
            return self.stop(Malformed::Bounds);
        }
        if u32_at(block, at) != Some(NDP16_SIGNATURE) {
            return self.stop(Malformed::Signature);
        }
        let Some(len) = u16_at(block, at + 4).map(usize::from) else {
            return self.stop(Malformed::Bounds);
        };
        if len < NDP16_ONE || !len.is_multiple_of(4) || at + len > block.len() {
            return self.stop(Malformed::Bounds);
        }
        self.table = at;
        self.entry = at + 8;
    }

    /// Why the walk ended early, if it did.
    pub const fn malformed(&self) -> Option<Malformed> {
        self.malformed
    }

    /// The next datagram's place in `block`: `(offset, length)`. `None` at the end.
    pub fn next(&mut self, block: &[u8]) -> Option<(usize, usize)> {
        while !self.done {
            let table_len = usize::from(u16_at(block, self.table + 4)?);
            let end = self.table + table_len;
            let entry = (self.entry + 4 <= end)
                .then(|| Some((u16_at(block, self.entry)?, u16_at(block, self.entry + 2)?)))
                .flatten();
            match entry {
                Some((0, _) | (_, 0)) | None => {
                    // The end of this table: the next one, if it names one.
                    let next = u16_at(block, self.table + 6).map_or(0, usize::from);
                    if next == 0 {
                        self.done = true;
                        return None;
                    }
                    self.enter(block, next);
                }
                Some((offset, len)) => {
                    self.entry += 4;
                    let (offset, len) = (usize::from(offset), usize::from(len));
                    if offset < NTH16_LEN || offset + len > block.len() {
                        self.stop(Malformed::Bounds);
                        return None;
                    }
                    return Some((offset, len));
                }
            }
        }
        None
    }
}
