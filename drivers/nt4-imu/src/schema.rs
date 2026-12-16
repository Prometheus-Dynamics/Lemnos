//! Where a field lies in an NT4 struct value, from the struct's schema text: declarations such as
//! `double accel[3];double gyro[3];int32 count`, packed in order, little-endian, with no padding.
//! Only fixed-size scalar types are laid out here. A schema with another type (a nested struct, an
//! enum, a bit field) before the field asked for is refused, since its size cannot be known.

/// A three-axis field: where it starts and how wide each axis is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Triad {
    pub offset: usize,
    /// 8 for `double`, 4 for `float`.
    pub width: usize,
}

impl Triad {
    /// The bytes a value must hold for this field to be read.
    pub const fn end(&self) -> usize {
        self.offset + 3 * self.width
    }

    /// The field's three axes from `value`, or `None` when the value is too short.
    pub fn read(&self, value: &[u8]) -> Option<[f64; 3]> {
        let bytes = value.get(self.offset..self.end())?;
        let mut out = [0.0; 3];
        for (axis, chunk) in out.iter_mut().zip(bytes.chunks_exact(self.width)) {
            *axis = if self.width == 8 {
                let mut b = [0u8; 8];
                b.copy_from_slice(chunk);
                f64::from_le_bytes(b)
            } else {
                let mut b = [0u8; 4];
                b.copy_from_slice(chunk);
                f64::from(f32::from_le_bytes(b))
            };
        }
        Some(out)
    }
}

/// The size in bytes of a fixed-size scalar type, `None` for any other.
fn size_of(ty: &str) -> Option<usize> {
    Some(match ty {
        "bool" | "char" | "int8" | "uint8" => 1,
        "int16" | "uint16" => 2,
        "int32" | "uint32" | "float" | "float32" => 4,
        "int64" | "uint64" | "double" | "float64" => 8,
        _ => return None,
    })
}

/// Where `field` lies in a value of the struct `schema` describes. It must be a `double[3]` or a
/// `float[3]`. The words say why it cannot be found.
pub fn triad(schema: &str, field: &str) -> Result<Triad, &'static str> {
    let mut offset = 0usize;
    for decl in schema.split(';').map(str::trim).filter(|d| !d.is_empty()) {
        if decl.starts_with("enum") || decl.contains(':') {
            return Err("an enum or bit field comes before the field: its size is not known");
        }
        let (ty, rest) = decl
            .split_once(char::is_whitespace)
            .ok_or("a declaration has no name")?;
        let rest = rest.trim();
        let (name, count) = match rest.split_once('[') {
            Some((name, count)) => {
                let count = count
                    .strip_suffix(']')
                    .and_then(|c| c.trim().parse::<usize>().ok())
                    .ok_or("an array declaration has no count")?;
                (name.trim(), count)
            }
            None => (rest, 1),
        };
        if name == field {
            let width = match ty {
                "double" | "float64" => 8,
                "float" | "float32" => 4,
                _ => return Err("the field is not a double[3] or a float[3]"),
            };
            return if count == 3 {
                Ok(Triad { offset, width })
            } else {
                Err("the field is not a double[3] or a float[3]")
            };
        }
        let size = size_of(ty)
            .ok_or("a field of a type whose size is not known comes before the field")?;
        offset = size
            .checked_mul(count)
            .and_then(|bytes| offset.checked_add(bytes))
            .ok_or("the schema is too large")?;
    }
    Err("the schema has no such field")
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMU: &str = "double accel[3];double gyro[3];double quat[4];double pitchFlat";

    #[test]
    fn fields_are_found_where_they_lie() {
        assert_eq!(
            triad(IMU, "accel"),
            Ok(Triad {
                offset: 0,
                width: 8
            })
        );
        assert_eq!(
            triad(IMU, "gyro"),
            Ok(Triad {
                offset: 24,
                width: 8
            })
        );
        assert_eq!(
            triad("bool ok;int16 n; float rate[3]", "rate"),
            Ok(Triad {
                offset: 3,
                width: 4
            })
        );
    }

    #[test]
    fn a_field_that_is_not_a_triad_or_cannot_be_placed_is_refused() {
        assert!(triad(IMU, "quat").is_err(), "four axes");
        assert!(triad(IMU, "pitchFlat").is_err(), "one value");
        assert!(triad(IMU, "missing").is_err());
        assert!(triad("int32 v[3]", "v").is_err(), "not floating point");
        assert!(
            triad("Other inner;double gyro[3]", "gyro").is_err(),
            "nested struct first"
        );
        assert!(triad("enum {a=1} int8 e;double gyro[3]", "gyro").is_err());
        assert!(triad("int8 b:4;double gyro[3]", "gyro").is_err());
        assert!(triad("double gyro[", "gyro").is_err());
    }

    #[test]
    fn a_value_is_read_little_endian() {
        let t = triad(IMU, "gyro").unwrap();
        let mut value = vec![0u8; 80];
        for (i, v) in [1.5f64, -2.0, 0.25].iter().enumerate() {
            value[24 + 8 * i..32 + 8 * i].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(t.read(&value), Some([1.5, -2.0, 0.25]));
        assert_eq!(t.read(&value[..40]), None);
        let f = Triad {
            offset: 0,
            width: 4,
        };
        let mut v = Vec::new();
        for x in [1.0f32, 2.0, 3.0] {
            v.extend(x.to_le_bytes());
        }
        assert_eq!(f.read(&v), Some([1.0, 2.0, 3.0]));
    }
}
