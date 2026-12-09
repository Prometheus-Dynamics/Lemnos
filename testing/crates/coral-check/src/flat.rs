//! Just enough of the FlatBuffers and FlexBuffers binary formats to read an Edge TPU model:
//! tables, vectors, strings and nested buffers; a FlexBuffers map looked up by key. Every offset
//! is checked against the buffer; a bad one reads as absent.
//!
//! The formats are Google's public FlatBuffers documentation ("FlatBuffers internals", and
//! "FlexBuffers"); nothing here is copied from their library.

/// A FlatBuffers table.
#[derive(Clone, Copy)]
pub struct Table<'a> {
    buf: &'a [u8],
    at: usize,
}

fn u8_at(buf: &[u8], at: usize) -> Option<u8> {
    buf.get(at).copied()
}

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(buf: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(buf: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

/// The root table of a buffer, checking its file identifier when one is given.
pub fn root<'a>(buf: &'a [u8], identifier: Option<&[u8; 4]>) -> Option<Table<'a>> {
    if let Some(id) = identifier
        && buf.get(4..8)? != id
    {
        return None;
    }
    let at = u32_at(buf, 0)? as usize;
    Table::at(buf, at)
}

impl<'a> Table<'a> {
    fn at(buf: &'a [u8], at: usize) -> Option<Self> {
        // The table must hold its vtable offset.
        buf.get(at..at + 4)?;
        Some(Self { buf, at })
    }

    /// Where field `index`'s value is in the buffer, if the field is present.
    fn field(&self, index: usize) -> Option<usize> {
        let vtable = (self.at as i64 - i64::from(i32_at(self.buf, self.at)?)) as usize;
        let vtable_bytes = usize::from(u16_at(self.buf, vtable)?);
        let entry = 4 + 2 * index;
        if entry + 2 > vtable_bytes {
            return None;
        }
        let offset = usize::from(u16_at(self.buf, vtable + entry)?);
        (offset != 0).then_some(self.at + offset)
    }

    /// The position an offset field points at.
    fn target(&self, index: usize) -> Option<usize> {
        let at = self.field(index)?;
        Some(at + u32_at(self.buf, at)? as usize)
    }

    pub fn u8(&self, index: usize, default: u8) -> u8 {
        self.field(index)
            .and_then(|at| u8_at(self.buf, at))
            .unwrap_or(default)
    }

    pub fn bool(&self, index: usize) -> bool {
        self.u8(index, 0) != 0
    }

    pub fn i16(&self, index: usize, default: i16) -> i16 {
        self.field(index)
            .and_then(|at| u16_at(self.buf, at))
            .map_or(default, |v| v as i16)
    }

    pub fn i32(&self, index: usize, default: i32) -> i32 {
        self.field(index)
            .and_then(|at| i32_at(self.buf, at))
            .unwrap_or(default)
    }

    pub fn u32(&self, index: usize, default: u32) -> u32 {
        self.field(index)
            .and_then(|at| u32_at(self.buf, at))
            .unwrap_or(default)
    }

    pub fn u64(&self, index: usize, default: u64) -> u64 {
        self.field(index)
            .and_then(|at| u64_at(self.buf, at))
            .unwrap_or(default)
    }

    pub fn table(&self, index: usize) -> Option<Table<'a>> {
        Table::at(self.buf, self.target(index)?)
    }

    /// A vector of bytes, or a string's bytes.
    pub fn bytes(&self, index: usize) -> Option<&'a [u8]> {
        let at = self.target(index)?;
        let len = u32_at(self.buf, at)? as usize;
        self.buf.get(at + 4..at + 4 + len)
    }

    pub fn string(&self, index: usize) -> Option<&'a str> {
        core::str::from_utf8(self.bytes(index)?).ok()
    }

    /// A vector of tables.
    pub fn tables(&self, index: usize) -> Vec<Table<'a>> {
        let Some(at) = self.target(index) else {
            return Vec::new();
        };
        let len = u32_at(self.buf, at).unwrap_or(0) as usize;
        (0..len)
            .filter_map(|i| {
                let slot = at + 4 + 4 * i;
                let to = slot + u32_at(self.buf, slot)? as usize;
                Table::at(self.buf, to)
            })
            .collect()
    }

    /// A vector of strings, each as bytes.
    pub fn byte_strings(&self, index: usize) -> Vec<&'a [u8]> {
        let Some(at) = self.target(index) else {
            return Vec::new();
        };
        let len = u32_at(self.buf, at).unwrap_or(0) as usize;
        (0..len)
            .filter_map(|i| {
                let slot = at + 4 + 4 * i;
                let to = slot + u32_at(self.buf, slot)? as usize;
                let n = u32_at(self.buf, to)? as usize;
                self.buf.get(to + 4..to + 4 + n)
            })
            .collect()
    }
}

/// A FlexBuffers value's type, from its packed type byte (`type << 2 | width code`).
mod flex_type {
    pub const INT: u8 = 1;
    pub const KEY: u8 = 4;
    pub const STRING: u8 = 5;
    pub const MAP: u8 = 9;
    pub const VECTOR: u8 = 10;
    pub const BLOB: u8 = 25;
}

fn uint_of(buf: &[u8], at: usize, width: usize) -> Option<u64> {
    let bytes = buf.get(at..at + width)?;
    let mut b = [0u8; 8];
    b[..width].copy_from_slice(bytes);
    Some(u64::from_le_bytes(b))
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
            at: n.checked_sub(2 + width)?,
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
        let off = uint_of(self.buf, self.at, self.parent_width)? as usize;
        self.at.checked_sub(off)
    }

    /// The bytes of a string or a blob.
    fn bytes(&self) -> Option<&'a [u8]> {
        if !matches!(self.kind(), flex_type::STRING | flex_type::BLOB) {
            return None;
        }
        let at = self.deref()?;
        let w = self.own_width();
        let len = uint_of(self.buf, at.checked_sub(w)?, w)? as usize;
        self.buf.get(at..at + len)
    }

    fn int(&self) -> Option<i64> {
        (self.kind() == flex_type::INT).then(|| {
            let w = self.parent_width;
            let v = uint_of(self.buf, self.at, w).unwrap_or(0);
            let shift = 64 - 8 * w as u32;
            ((v << shift) as i64) >> shift
        })
    }

    /// A map's value for `key`.
    fn get(&self, key: &str) -> Option<Flex<'a>> {
        if self.kind() != flex_type::MAP {
            return None;
        }
        let values = self.deref()?;
        let w = self.own_width();
        let len = uint_of(self.buf, values.checked_sub(w)?, w)? as usize;
        // Before the length: the keys vector's offset and its width.
        let keys_slot = values.checked_sub(3 * w)?;
        let keys = keys_slot.checked_sub(uint_of(self.buf, keys_slot, w)? as usize)?;
        let keys_width = uint_of(self.buf, values.checked_sub(2 * w)?, w)? as usize;
        let types = values + len * w;
        for i in 0..len {
            let key_slot = keys + i * keys_width;
            let key_at = key_slot.checked_sub(uint_of(self.buf, key_slot, keys_width)? as usize)?;
            let end = self.buf.get(key_at..)?.iter().position(|&b| b == 0)?;
            if self.buf.get(key_at..key_at + end)? == key.as_bytes() {
                return Some(Flex {
                    buf: self.buf,
                    at: values + i * w,
                    parent_width: w,
                    packed: *self.buf.get(types + i)?,
                });
            }
        }
        let _ = flex_type::KEY;
        None
    }

    /// A vector's elements (an untyped vector: each element has its own type byte).
    fn elements(&self) -> Vec<Flex<'a>> {
        if self.kind() != flex_type::VECTOR {
            return Vec::new();
        }
        let Some(values) = self.deref() else {
            return Vec::new();
        };
        let w = self.own_width();
        let Some(len) = values
            .checked_sub(w)
            .and_then(|at| uint_of(self.buf, at, w))
        else {
            return Vec::new();
        };
        let types = values + len as usize * w;
        (0..len as usize)
            .filter_map(|i| {
                Some(Flex {
                    buf: self.buf,
                    at: values + i * w,
                    parent_width: w,
                    packed: *self.buf.get(types + i)?,
                })
            })
            .collect()
    }
}

/// The executables an Edge TPU custom op's options carry (libedgetpu `tflite/custom_op_data.cc`:
/// a FlexBuffers map; key "4" the first serialized package, key "7" a vector of the rest, key
/// "6" one chip number per package).
pub fn custom_op_packages(options: &[u8]) -> Option<Vec<&[u8]>> {
    let map = Flex::root(options)?;
    let mut packages = vec![map.get("4")?.bytes()?];
    if let Some(rest) = map.get("7") {
        for e in rest.elements() {
            packages.push(e.bytes()?);
        }
    }
    if let Some(chips) = map.get("6") {
        let chips = chips.elements();
        if chips.len() != packages.len() || chips.iter().any(|c| c.int().is_none()) {
            return None;
        }
    }
    Some(packages)
}
