//! The part of MessagePack an NT4 value message uses: an array of four, `[topic id, time in µs,
//! type, value]`, with integers, and a value of any type (this reader keeps a binary or text
//! value's bytes and skips the rest). Nothing is allocated.

/// One value as this reader keeps it.
#[derive(Debug, PartialEq)]
pub enum Value<'a> {
    Int(i64),
    /// A binary (`bin`) or text (`str`) value's bytes.
    Bytes(&'a [u8]),
    /// Any other value, skipped.
    Other,
}

/// A reader over a buffer of MessagePack values.
pub struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

/// The buffer ends inside a value, or holds a byte MessagePack does not use.
#[derive(Debug, PartialEq, Eq)]
pub struct Bad;

impl<'a> Reader<'a> {
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }

    pub const fn done(&self) -> bool {
        self.at >= self.buf.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Bad> {
        let end = self.at.checked_add(n).ok_or(Bad)?;
        let bytes = self.buf.get(self.at..end).ok_or(Bad)?;
        self.at = end;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8, Bad> {
        Ok(self.take(1)?[0])
    }

    fn be(&mut self, n: usize) -> Result<u64, Bad> {
        Ok(self
            .take(n)?
            .iter()
            .fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
    }

    /// The length of the array that starts here.
    pub fn array(&mut self) -> Result<usize, Bad> {
        match self.byte()? {
            b @ 0x90..=0x9F => Ok(usize::from(b & 0x0F)),
            0xDC => Ok(self.be(2)? as usize),
            0xDD => usize::try_from(self.be(4)?).map_err(|_| Bad),
            _ => Err(Bad),
        }
    }

    /// The next value.
    pub fn value(&mut self) -> Result<Value<'a>, Bad> {
        let b = self.byte()?;
        Ok(match b {
            0x00..=0x7F => Value::Int(i64::from(b)),
            0xE0..=0xFF => Value::Int(i64::from(b as i8)),
            0xCC => Value::Int(self.be(1)? as i64),
            0xCD => Value::Int(self.be(2)? as i64),
            0xCE => Value::Int(self.be(4)? as i64),
            0xCF => Value::Int(i64::try_from(self.be(8)?).map_err(|_| Bad)?),
            0xD0 => Value::Int(i64::from(self.be(1)? as u8 as i8)),
            0xD1 => Value::Int(i64::from(self.be(2)? as u16 as i16)),
            0xD2 => Value::Int(i64::from(self.be(4)? as u32 as i32)),
            0xD3 => Value::Int(self.be(8)? as i64),
            0xA0..=0xBF => Value::Bytes(self.take(usize::from(b & 0x1F))?),
            0xC4 | 0xD9 => {
                let n = self.be(1)? as usize;
                Value::Bytes(self.take(n)?)
            }
            0xC5 | 0xDA => {
                let n = self.be(2)? as usize;
                Value::Bytes(self.take(n)?)
            }
            0xC6 | 0xDB => {
                let n = usize::try_from(self.be(4)?).map_err(|_| Bad)?;
                Value::Bytes(self.take(n)?)
            }
            0xC0 | 0xC2 | 0xC3 => Value::Other,
            0xCA => {
                self.take(4)?;
                Value::Other
            }
            0xCB => {
                self.take(8)?;
                Value::Other
            }
            0x90..=0x9F | 0xDC | 0xDD => {
                self.at -= 1;
                let n = self.array()?;
                for _ in 0..n {
                    self.value()?;
                }
                Value::Other
            }
            0x80..=0x8F | 0xDE | 0xDF => {
                let n = match b {
                    0xDE => self.be(2)? as usize,
                    0xDF => usize::try_from(self.be(4)?).map_err(|_| Bad)?,
                    _ => usize::from(b & 0x0F),
                };
                for _ in 0..n.checked_mul(2).ok_or(Bad)? {
                    self.value()?;
                }
                Value::Other
            }
            // Extension types are not in NT4; 0xC1 is never used.
            _ => return Err(Bad),
        })
    }
}

/// An NT4 time sync message, `[-1, 0, 2, client_us]`: the server answers with the same array,
/// its own time in place of the 0.
pub fn sync(client_us: u64) -> [u8; 13] {
    let mut m = [0x94, 0xFF, 0x00, 0x02, 0xCF, 0, 0, 0, 0, 0, 0, 0, 0];
    m[5..].copy_from_slice(&client_us.to_be_bytes());
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_message_reads_back() {
        // [7, 1_000_000, 5, bin(3)] then [-1, 300, 2, 1.5f64]
        let mut buf = vec![
            0x94, 0x07, 0xCE, 0x00, 0x0F, 0x42, 0x40, 0x05, 0xC4, 3, 1, 2, 3,
        ];
        buf.extend([0x94, 0xFF, 0xCD, 0x01, 0x2C, 0x02, 0xCB]);
        buf.extend(1.5f64.to_be_bytes());
        let mut r = Reader::new(&buf);
        assert_eq!(r.array(), Ok(4));
        assert_eq!(r.value(), Ok(Value::Int(7)));
        assert_eq!(r.value(), Ok(Value::Int(1_000_000)));
        assert_eq!(r.value(), Ok(Value::Int(5)));
        assert_eq!(r.value(), Ok(Value::Bytes(&[1, 2, 3])));
        assert_eq!(r.array(), Ok(4));
        assert_eq!(r.value(), Ok(Value::Int(-1)));
        assert_eq!(r.value(), Ok(Value::Int(300)));
        assert_eq!(r.value(), Ok(Value::Int(2)));
        assert_eq!(r.value(), Ok(Value::Other));
        assert!(r.done());
    }

    #[test]
    fn a_time_sync_message_reads_back() {
        let m = sync(1_234_567_890_123);
        let mut r = Reader::new(&m);
        assert_eq!(r.array(), Ok(4));
        assert_eq!(r.value(), Ok(Value::Int(-1)));
        assert_eq!(r.value(), Ok(Value::Int(0)));
        assert_eq!(r.value(), Ok(Value::Int(2)));
        assert_eq!(r.value(), Ok(Value::Int(1_234_567_890_123)));
        assert!(r.done());
    }

    #[test]
    fn nested_values_are_skipped_and_a_short_buffer_is_refused() {
        // [1, {"a": [true, nil]}] then a str
        let buf = [
            0x92, 0x01, 0x81, 0xA1, b'a', 0x92, 0xC3, 0xC0, 0xA2, b'h', b'i',
        ];
        let mut r = Reader::new(&buf);
        assert_eq!(r.array(), Ok(2));
        assert_eq!(r.value(), Ok(Value::Int(1)));
        assert_eq!(r.value(), Ok(Value::Other));
        assert_eq!(r.value(), Ok(Value::Bytes(b"hi")));
        assert_eq!(Reader::new(&[0xC4, 5, 1]).value(), Err(Bad));
        assert_eq!(Reader::new(&[0xC1]).value(), Err(Bad));
        assert_eq!(
            Reader::new(&[0xD3, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]).value(),
            Ok(Value::Int(-2))
        );
    }
}
