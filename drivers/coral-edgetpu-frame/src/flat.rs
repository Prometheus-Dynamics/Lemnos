//! Just enough of the FlatBuffers and FlexBuffers binary formats to read an Edge TPU model:
//! tables, vectors, strings and nested buffers; a FlexBuffers map looked up by key. Every offset
//! is checked against the buffer with arithmetic that cannot overflow; a bad one reads as absent.
//!
//! The formats are Google's public FlatBuffers documentation ("FlatBuffers internals", and
//! "FlexBuffers"); nothing here is copied from their library.

use alloc::vec::Vec;

/// `len` bytes of `buf` from `at`, if they are all there.
fn span(buf: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    buf.get(at..at.checked_add(len)?)
}

fn uint(buf: &[u8], at: usize, width: usize) -> Option<u64> {
    let bytes = span(buf, at, width)?;
    let mut b = [0u8; 8];
    b.get_mut(..width)?.copy_from_slice(bytes);
    Some(u64::from_le_bytes(b))
}

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    uint(buf, at, 2).map(|v| v as u16)
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    uint(buf, at, 4).map(|v| v as u32)
}

fn usize_at(buf: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32_at(buf, at)?).ok()
}

/// A FlatBuffers table.
#[derive(Clone, Copy)]
pub(crate) struct Table<'a> {
    buf: &'a [u8],
    at: usize,
}

/// The root table of a buffer, checking its file identifier when one is given.
pub(crate) fn root<'a>(buf: &'a [u8], identifier: Option<&[u8; 4]>) -> Option<Table<'a>> {
    if let Some(id) = identifier
        && span(buf, 4, 4)? != id
    {
        return None;
    }
    Table::at(buf, usize_at(buf, 0)?)
}

impl<'a> Table<'a> {
    fn at(buf: &'a [u8], at: usize) -> Option<Self> {
        // The table must hold its vtable offset.
        span(buf, at, 4)?;
        Some(Self { buf, at })
    }

    /// Where field `index`'s value is in the buffer, if the field is present.
    fn field(&self, index: usize) -> Option<usize> {
        let back = i64::from(u32_at(self.buf, self.at)? as i32);
        let vtable = usize::try_from(i64::try_from(self.at).ok()?.checked_sub(back)?).ok()?;
        let vtable_bytes = usize::from(u16_at(self.buf, vtable)?);
        let entry = index.checked_mul(2)?.checked_add(4)?;
        if entry.checked_add(2)? > vtable_bytes {
            return None;
        }
        let offset = usize::from(u16_at(self.buf, vtable.checked_add(entry)?)?);
        if offset == 0 {
            return None;
        }
        self.at.checked_add(offset)
    }

    /// The position an offset field points at.
    fn target(&self, index: usize) -> Option<usize> {
        let at = self.field(index)?;
        at.checked_add(usize_at(self.buf, at)?)
    }

    fn scalar(&self, index: usize, width: usize) -> Option<u64> {
        uint(self.buf, self.field(index)?, width)
    }

    pub(crate) fn u8(&self, index: usize, default: u8) -> u8 {
        self.scalar(index, 1).map_or(default, |v| v as u8)
    }

    pub(crate) fn bool(&self, index: usize) -> bool {
        self.u8(index, 0) != 0
    }

    pub(crate) fn i16(&self, index: usize, default: i16) -> i16 {
        self.scalar(index, 2).map_or(default, |v| v as u16 as i16)
    }

    pub(crate) fn i32(&self, index: usize, default: i32) -> i32 {
        self.scalar(index, 4).map_or(default, |v| v as u32 as i32)
    }

    pub(crate) fn u32(&self, index: usize, default: u32) -> u32 {
        self.scalar(index, 4).map_or(default, |v| v as u32)
    }

    pub(crate) fn u64(&self, index: usize, default: u64) -> u64 {
        self.scalar(index, 8).unwrap_or(default)
    }

    pub(crate) fn table(&self, index: usize) -> Option<Table<'a>> {
        Table::at(self.buf, self.target(index)?)
    }

    /// A vector of bytes, or a string's bytes.
    pub(crate) fn bytes(&self, index: usize) -> Option<&'a [u8]> {
        let at = self.target(index)?;
        span(self.buf, at.checked_add(4)?, usize_at(self.buf, at)?)
    }

    pub(crate) fn string(&self, index: usize) -> Option<&'a str> {
        core::str::from_utf8(self.bytes(index)?).ok()
    }

    /// The positions a vector of offsets points at; `None` if any is out of the buffer.
    fn offsets(&self, index: usize) -> Option<Vec<usize>> {
        let Some(at) = self.target(index) else {
            return Some(Vec::new());
        };
        let len = usize_at(self.buf, at)?;
        // Each element takes 4 bytes: a length past the buffer is refused before anything is
        // allocated for it.
        span(self.buf, at.checked_add(4)?, len.checked_mul(4)?)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let slot = at.checked_add(4)?.checked_add(i.checked_mul(4)?)?;
            out.push(slot.checked_add(usize_at(self.buf, slot)?)?);
        }
        Some(out)
    }

    /// A vector of tables; `None` if any is out of the buffer.
    pub(crate) fn tables(&self, index: usize) -> Option<Vec<Table<'a>>> {
        self.offsets(index)?
            .into_iter()
            .map(|to| Table::at(self.buf, to))
            .collect()
    }

    /// A vector of strings, each as bytes; `None` if any is out of the buffer.
    pub(crate) fn byte_strings(&self, index: usize) -> Option<Vec<&'a [u8]>> {
        self.offsets(index)?
            .into_iter()
            .map(|to| span(self.buf, to.checked_add(4)?, usize_at(self.buf, to)?))
            .collect()
    }
}

/// A FlexBuffers value's type, from its packed type byte (`type << 2 | width code`).
mod flex_type {
    pub(crate) const INT: u8 = 1;
    pub(crate) const STRING: u8 = 5;
    pub(crate) const MAP: u8 = 9;
    pub(crate) const VECTOR: u8 = 10;
    pub(crate) const BLOB: u8 = 25;
}

/// A FlexBuffers value: where it is, its parent's width, and its packed type.
#[derive(Clone, Copy)]
struct Flex<'a> {
    buf: &'a [u8],
    at: usize,
    parent_width: usize,
    packed: u8,
}

impl<'a> Flex<'a> {
    fn root(buf: &'a [u8]) -> Option<Self> {
        let n = buf.len();
        let width = usize::from(*buf.get(n.checked_sub(1)?)?);
        let packed = *buf.get(n.checked_sub(2)?)?;
        if !matches!(width, 1 | 2 | 4 | 8) {
            return None;
        }
        Some(Self {
            buf,
            at: n.checked_sub(2)?.checked_sub(width)?,
            parent_width: width,
            packed,
        })
    }

    fn kind(&self) -> u8 {
        self.packed >> 2
    }

    fn own_width(&self) -> usize {
        1 << (self.packed & 3)
    }

    /// Where an offset value points.
    fn deref(&self) -> Option<usize> {
        let off = usize::try_from(uint(self.buf, self.at, self.parent_width)?).ok()?;
        self.at.checked_sub(off)
    }

    /// A vector's (or map's) values: where they start, their width and their count. The count
    /// and the type bytes after them are checked to be in the buffer.
    fn values(&self) -> Option<(usize, usize, usize)> {
        let values = self.deref()?;
        let w = self.own_width();
        let len = usize::try_from(uint(self.buf, values.checked_sub(w)?, w)?).ok()?;
        span(self.buf, values, len.checked_mul(w)?.checked_add(len)?)?;
        Some((values, w, len))
    }

    fn element(&self, values: usize, w: usize, len: usize, i: usize) -> Option<Flex<'a>> {
        let types = values.checked_add(len.checked_mul(w)?)?;
        Some(Flex {
            buf: self.buf,
            at: values.checked_add(i.checked_mul(w)?)?,
            parent_width: w,
            packed: *self.buf.get(types.checked_add(i)?)?,
        })
    }

    /// The bytes of a string or a blob.
    fn bytes(&self) -> Option<&'a [u8]> {
        if !matches!(self.kind(), flex_type::STRING | flex_type::BLOB) {
            return None;
        }
        let at = self.deref()?;
        let w = self.own_width();
        let len = usize::try_from(uint(self.buf, at.checked_sub(w)?, w)?).ok()?;
        span(self.buf, at, len)
    }

    fn is_int(&self) -> bool {
        self.kind() == flex_type::INT
    }

    /// A map's value for `key`.
    fn get(&self, key: &str) -> Option<Flex<'a>> {
        if self.kind() != flex_type::MAP {
            return None;
        }
        let (values, w, len) = self.values()?;
        // Before the count: the keys vector's offset and its width.
        let keys_slot = values.checked_sub(w.checked_mul(3)?)?;
        let keys = keys_slot.checked_sub(usize::try_from(uint(self.buf, keys_slot, w)?).ok()?)?;
        let keys_width =
            usize::try_from(uint(self.buf, values.checked_sub(w.checked_mul(2)?)?, w)?).ok()?;
        if !matches!(keys_width, 1 | 2 | 4 | 8) {
            return None;
        }
        for i in 0..len {
            let key_slot = keys.checked_add(i.checked_mul(keys_width)?)?;
            let back = usize::try_from(uint(self.buf, key_slot, keys_width)?).ok()?;
            let key_at = key_slot.checked_sub(back)?;
            let end = self.buf.get(key_at..)?.iter().position(|&b| b == 0)?;
            if span(self.buf, key_at, end)? == key.as_bytes() {
                return self.element(values, w, len, i);
            }
        }
        None
    }

    /// A vector's elements (an untyped vector: each element has its own type byte).
    fn elements(&self) -> Option<Vec<Flex<'a>>> {
        if self.kind() != flex_type::VECTOR {
            return None;
        }
        let (values, w, len) = self.values()?;
        (0..len).map(|i| self.element(values, w, len, i)).collect()
    }
}

/// The packages an Edge TPU custom op's options carry (libedgetpu `tflite/custom_op_data.cc`:
/// a FlexBuffers map; key "4" the first serialized package, key "7" a vector of the rest, key
/// "6" one chip number per package).
pub(crate) fn custom_op_packages(options: &[u8]) -> Option<Vec<&[u8]>> {
    let map = Flex::root(options)?;
    let mut packages = alloc::vec![map.get("4")?.bytes()?];
    if let Some(rest) = map.get("7") {
        for e in rest.elements()? {
            packages.push(e.bytes()?);
        }
    }
    if let Some(chips) = map.get("6") {
        let chips = chips.elements()?;
        if chips.len() != packages.len() || !chips.iter().all(Flex::is_int) {
            return None;
        }
    }
    Some(packages)
}
