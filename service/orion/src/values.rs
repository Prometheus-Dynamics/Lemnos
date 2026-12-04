//! Reads one value item from a method's reply, from its shape alone. Nothing here knows
//! what the value means: a value is a number (scaled by its item's exponent), a flag, or an
//! optional number that may be absent. Layout follows `lemnos-ctl`: little-endian, one byte for
//! a bool or an option tag, a `u32` length before a string or a byte run.

use core::fmt;

use lemnos_wire::OwnedShape;

/// A value as Orion carries it.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    Number(f64),
    Flag(bool),
    Text(String),
    Bytes(Vec<u8>),
    /// An optional number the device does not give now (`None` in its reply).
    Absent,
}

/// What an item publishes as, found once from its method's shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plain {
    /// A number. `float` is whether it is a float (its placeholder is NaN) or an integer (0).
    Number {
        float: bool,
    },
    Flag,
    /// An optional number: a number field and a `<item>.present` flag beside it. `float` is
    /// whether the number is a float, which decides the placeholder an absent value publishes.
    Optional {
        float: bool,
    },
    /// UTF-8 text from a subscribable out-buffer text reading.
    Text,
    /// Raw bytes from a subscribable out-buffer byte reading (such as a colour array).
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The reply is shorter than its shape.
    Short,
    /// The field the item names is not in the reply's record.
    NoField,
    /// A bool byte that is neither 0 nor 1.
    NotBool(u8),
    /// An option tag that is neither 0 (none) nor 1 (some).
    NotOption(u8),
    /// A text reading's reply is not valid UTF-8.
    NotUtf8,
    /// The shape has no plain value (see [`plain_of`]).
    Unsupported,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => f.write_str("the reply is shorter than its shape"),
            Self::NoField => f.write_str("the reply has no such field"),
            Self::NotBool(byte) => write!(f, "{byte} isn't a bool"),
            Self::NotOption(byte) => write!(f, "{byte} isn't an option tag"),
            Self::NotUtf8 => f.write_str("the reply is not valid UTF-8"),
            Self::Unsupported => f.write_str("the shape has no plain value"),
        }
    }
}

/// The publishable kind of an item's reply, or `None` when it has none (a string, a byte run,
/// a list, a record with no such field, a unit).
pub fn plain_of(shape: &OwnedShape, field: Option<&str>) -> Option<Plain> {
    let shape = select(shape, field)?;
    match shape {
        OwnedShape::Bool => Some(Plain::Flag),
        OwnedShape::Option(inner) => number_float(inner).map(|float| Plain::Optional { float }),
        other => number_float(other).map(|float| Plain::Number { float }),
    }
}

/// Whether `shape` is a number, and if so whether it is a float. `None` for anything else.
fn number_float(shape: &OwnedShape) -> Option<bool> {
    match shape {
        OwnedShape::F32 | OwnedShape::F64 => Some(true),
        OwnedShape::U8
        | OwnedShape::U16
        | OwnedShape::U32
        | OwnedShape::U64
        | OwnedShape::I8
        | OwnedShape::I16
        | OwnedShape::I32
        | OwnedShape::I64 => Some(false),
        _ => None,
    }
}

/// The shape of the named field, or of the whole reply when there is no field.
fn select<'a>(shape: &'a OwnedShape, field: Option<&str>) -> Option<&'a OwnedShape> {
    let Some(field) = field else {
        return Some(shape);
    };
    let OwnedShape::Record(fields) = shape else {
        return None;
    };
    fields
        .iter()
        .find(|(name, _)| name == field)
        .map(|(_, inner)| inner)
}

/// Reads a reply. A number is scaled by `10^exponent`, as the item's unit says.
pub fn read(
    shape: &OwnedShape,
    field: Option<&str>,
    exponent: i8,
    reply: &[u8],
) -> Result<Reading, ReadError> {
    let mut cursor = Cursor(reply);
    let shape = match field {
        None => shape,
        Some(wanted) => {
            let OwnedShape::Record(fields) = shape else {
                return Err(ReadError::NoField);
            };
            // A record is a block: its length, then its fields.
            cursor.take::<4>()?;
            let mut found = None;
            for (name, inner) in fields {
                if name == wanted {
                    found = Some(inner);
                    break;
                }
                skip(inner, &mut cursor)?;
            }
            found.ok_or(ReadError::NoField)?
        }
    };
    let scale = 10f64.powi(i32::from(exponent));
    read_value(shape, scale, &mut cursor)
}

/// Reads a raw out-buffer reply for a [`Plain::Text`] or [`Plain::Bytes`] item.
pub fn read_out(plain: Plain, reply: &[u8]) -> Result<Reading, ReadError> {
    match plain {
        Plain::Text => core::str::from_utf8(reply)
            .map(|text| Reading::Text(text.to_owned()))
            .map_err(|_| ReadError::NotUtf8),
        Plain::Bytes => Ok(Reading::Bytes(reply.to_vec())),
        _ => Err(ReadError::Unsupported),
    }
}

/// Reads one value of `shape` from the cursor, scaled by `scale`.
fn read_value(
    shape: &OwnedShape,
    scale: f64,
    cursor: &mut Cursor<'_>,
) -> Result<Reading, ReadError> {
    Ok(match shape {
        OwnedShape::Option(inner) => match cursor.take::<1>()?[0] {
            0 => Reading::Absent,
            1 => read_value(inner, scale, cursor)?,
            other => return Err(ReadError::NotOption(other)),
        },
        OwnedShape::Bool => match cursor.take::<1>()?[0] {
            0 => Reading::Flag(false),
            1 => Reading::Flag(true),
            other => return Err(ReadError::NotBool(other)),
        },
        OwnedShape::U8 => Reading::Number(f64::from(u8::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::I8 => Reading::Number(f64::from(i8::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::U16 => Reading::Number(f64::from(u16::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::I16 => Reading::Number(f64::from(i16::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::U32 => Reading::Number(f64::from(u32::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::I32 => Reading::Number(f64::from(i32::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::F32 => Reading::Number(f64::from(f32::from_le_bytes(cursor.take()?)) * scale),
        OwnedShape::U64 => Reading::Number(u64::from_le_bytes(cursor.take()?) as f64 * scale),
        OwnedShape::I64 => Reading::Number(i64::from_le_bytes(cursor.take()?) as f64 * scale),
        OwnedShape::F64 => Reading::Number(f64::from_le_bytes(cursor.take()?) * scale),
        _ => return Err(ReadError::Unsupported),
    })
}

/// Steps over one whole value of `shape`.
fn skip(shape: &OwnedShape, cursor: &mut Cursor<'_>) -> Result<(), ReadError> {
    match shape {
        OwnedShape::Unit => Ok(()),
        OwnedShape::Bool | OwnedShape::U8 | OwnedShape::I8 => cursor.take::<1>().map(drop),
        OwnedShape::U16 | OwnedShape::I16 => cursor.take::<2>().map(drop),
        OwnedShape::U32 | OwnedShape::I32 | OwnedShape::F32 => cursor.take::<4>().map(drop),
        OwnedShape::U64 | OwnedShape::I64 | OwnedShape::F64 => cursor.take::<8>().map(drop),
        OwnedShape::Str | OwnedShape::Bytes => {
            let len = u32::from_le_bytes(cursor.take()?) as usize;
            cursor.run(len).map(drop)
        }
        OwnedShape::Option(inner) => {
            if cursor.take::<1>()?[0] == 0 {
                Ok(())
            } else {
                skip(inner, cursor)
            }
        }
        OwnedShape::Array(inner, count) => {
            for _ in 0..*count {
                skip(inner, cursor)?;
            }
            Ok(())
        }
        OwnedShape::Record(_) => {
            // A record is a block: its length, then its fields, which are stepped over whole.
            let len = u32::from_le_bytes(cursor.take()?) as usize;
            cursor.run(len).map(drop)
        }
    }
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn run(&mut self, n: usize) -> Result<&'a [u8], ReadError> {
        if self.0.len() < n {
            return Err(ReadError::Short);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], ReadError> {
        self.run(N)?.try_into().map_err(|_| ReadError::Short)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(fields: &[(&str, OwnedShape)]) -> OwnedShape {
        OwnedShape::Record(
            fields
                .iter()
                .map(|(name, shape)| ((*name).to_owned(), shape.clone()))
                .collect(),
        )
    }

    #[test]
    fn a_scalar_reads_scaled_by_its_exponent() {
        let reply = 1234i32.to_le_bytes();
        assert_eq!(
            read(&OwnedShape::I32, None, -3, &reply),
            Ok(Reading::Number(1.234))
        );
        assert_eq!(
            read(&OwnedShape::I32, None, 0, &reply),
            Ok(Reading::Number(1234.0))
        );
    }

    #[test]
    fn a_bool_reads_as_a_flag_and_other_bytes_are_refused() {
        assert_eq!(
            read(&OwnedShape::Bool, None, 0, &[1]),
            Ok(Reading::Flag(true))
        );
        assert_eq!(
            read(&OwnedShape::Bool, None, 0, &[7]),
            Err(ReadError::NotBool(7))
        );
    }

    #[test]
    fn a_named_field_is_found_past_the_fields_before_it() {
        let shape = record(&[
            ("tag", OwnedShape::Str),
            ("count", OwnedShape::U16),
            ("ok", OwnedShape::Bool),
        ]);
        // The block's length (10), then the fields.
        let mut reply = Vec::new();
        reply.extend_from_slice(&10u32.to_le_bytes());
        reply.extend_from_slice(&3u32.to_le_bytes());
        reply.extend_from_slice(b"abc");
        reply.extend_from_slice(&500u16.to_le_bytes());
        reply.push(1);
        assert_eq!(
            read(&shape, Some("count"), -1, &reply),
            Ok(Reading::Number(50.0))
        );
        assert_eq!(read(&shape, Some("ok"), 0, &reply), Ok(Reading::Flag(true)));
        assert_eq!(
            read(&shape, Some("nope"), 0, &reply),
            Err(ReadError::NoField)
        );
    }

    #[test]
    fn only_numbers_and_flags_are_plain() {
        assert_eq!(
            plain_of(&OwnedShape::F32, None),
            Some(Plain::Number { float: true })
        );
        assert_eq!(plain_of(&OwnedShape::Bool, None), Some(Plain::Flag));
        assert_eq!(plain_of(&OwnedShape::Str, None), None);
        assert_eq!(plain_of(&OwnedShape::Unit, None), None);
        let shape = record(&[("x", OwnedShape::F64), ("name", OwnedShape::Str)]);
        assert_eq!(
            plain_of(&shape, Some("x")),
            Some(Plain::Number { float: true })
        );
        assert_eq!(plain_of(&shape, Some("name")), None);
        assert_eq!(plain_of(&shape, None), None);
    }

    /// An optional number reads as `Some` when its tag is 1 and as absent when it is 0, and
    /// the bytes after an absent value are not read as its number.
    #[test]
    fn an_optional_number_reads_some_then_none_then_some() {
        let shape = OwnedShape::Option(Box::new(OwnedShape::F32));
        let some = [1u8, 0, 0, 0x80, 0x3f]; // 1.0
        assert_eq!(
            read(&shape, None, 0, &some),
            Ok(Reading::Number(1.0)),
            "Some reads its number"
        );
        let none = [0u8];
        assert_eq!(
            read(&shape, None, 0, &none),
            Ok(Reading::Absent),
            "None is absent, not a number"
        );
        assert_eq!(read(&shape, None, 0, &some), Ok(Reading::Number(1.0)));
    }

    /// Both tags of an optional number read (Some and None), where before they were refused.
    /// Fails before the change: an option was an unreadable shape.
    #[test]
    fn an_optional_number_is_read_at_all() {
        let shape = OwnedShape::Option(Box::new(OwnedShape::F32));
        assert!(read(&shape, None, 0, &[0]).is_ok(), "None reads");
        assert!(
            read(&shape, None, 0, &[1, 0, 0, 0x80, 0x3f]).is_ok(),
            "Some reads"
        );
    }

    #[test]
    fn an_option_tag_other_than_0_or_1_is_refused() {
        let shape = OwnedShape::Option(Box::new(OwnedShape::U8));
        assert_eq!(read(&shape, None, 0, &[7, 1]), Err(ReadError::NotOption(7)));
    }

    #[test]
    fn an_optional_number_is_plain_with_its_float_kind() {
        let float = OwnedShape::Option(Box::new(OwnedShape::F64));
        let integer = OwnedShape::Option(Box::new(OwnedShape::U16));
        let flag = OwnedShape::Option(Box::new(OwnedShape::Bool));
        assert_eq!(
            plain_of(&float, None),
            Some(Plain::Optional { float: true })
        );
        assert_eq!(
            plain_of(&integer, None),
            Some(Plain::Optional { float: false })
        );
        assert_eq!(
            plain_of(&flag, None),
            None,
            "an optional flag is not published"
        );
    }

    #[test]
    fn a_short_reply_is_an_error_not_a_panic() {
        assert_eq!(
            read(&OwnedShape::U32, None, 0, &[1, 2]),
            Err(ReadError::Short)
        );
    }

    #[test]
    fn out_buffer_text_and_bytes_readings_decode() {
        assert_eq!(
            read_out(Plain::Text, b"locate"),
            Ok(Reading::Text("locate".to_owned()))
        );
        assert_eq!(
            read_out(Plain::Text, &[0xff, 0xfe]),
            Err(ReadError::NotUtf8)
        );
        assert_eq!(
            read_out(Plain::Bytes, &[1, 2, 3, 4]),
            Ok(Reading::Bytes(vec![1, 2, 3, 4]))
        );
    }
}
