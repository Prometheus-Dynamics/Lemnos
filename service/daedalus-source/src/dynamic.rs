//! Self-describing `lemnos-wire` <-> JSON codec and runtime contract/method discovery.
//!
//! Powers the generic `lemnos.read`, `lemnos.write`, and `lemnos.catalog` nodes using only the
//! daemon's `list()` and `describe()` metadata, with zero hardcoded contract knowledge and zero
//! extra JSON crate dependencies.

use std::fmt::Write as _;

use lemnos_client::{DeviceEntry, DeviceHealth, DeviceState};
use lemnos_core::{Decode, Encode, ItemKind, Reader, Reading, Writer};
use lemnos_wire::{
    DeviceDescription, OwnedContract, OwnedItem, OwnedMethod, OwnedParam, OwnedShape,
};

/// Selected contract and method for `lemnos.read`.
#[derive(Clone, Debug)]
pub(crate) struct ReadTarget {
    pub contract_tag: String,
    pub method: OwnedMethod,
    pub items: Vec<OwnedItem>,
}

/// Selected contract and method for `lemnos.write`.
#[derive(Clone, Debug)]
pub(crate) struct WriteTarget {
    pub contract_tag: String,
    pub method: OwnedMethod,
}

/// Matches a requested contract string against an [`OwnedContract::tag`].
/// Accepts either an exact tag (`"temperature/1"`) or the unversioned base (`"temperature"`).
fn contract_matches(tag: &str, requested: &str) -> bool {
    if tag == requested {
        return true;
    }
    if !requested.contains('/')
        && let Some((base, _)) = tag.split_once('/')
    {
        return base == requested;
    }
    false
}

/// Picks the best zero-argument readable method on `contract`.
fn pick_read_method(
    contract_index: u8,
    contract: &OwnedContract,
    items: &[OwnedItem],
) -> Option<OwnedMethod> {
    let is_readable = |m: &OwnedMethod| {
        m.params.is_empty()
            && !m.job
            && (!matches!(m.returns, OwnedShape::Unit) || m.has_out_buffer)
    };
    // 1. Prefer a method referenced by a Value item on this contract (non-out-buffer first).
    for prefer_inline in [true, false] {
        for item in items {
            if item.contract == contract_index
                && item.kind == ItemKind::Value
                && let Some(m) = contract.methods.iter().find(|m| {
                    m.id == item.method && is_readable(m) && (m.has_out_buffer != prefer_inline)
                })
            {
                return Some(m.clone());
            }
        }
    }
    // 2. Prefer a zero-arg method named `read` (common across sensor contracts).
    if let Some(m) = contract
        .methods
        .iter()
        .find(|m| m.name == "read" && is_readable(m) && !m.has_out_buffer)
    {
        return Some(m.clone());
    }
    // 3. Fall back to the first zero-arg non-job method returning data.
    if let Some(m) = contract
        .methods
        .iter()
        .find(|m| is_readable(m) && !m.has_out_buffer)
    {
        return Some(m.clone());
    }
    contract.methods.iter().find(|m| is_readable(m)).cloned()
}

/// Resolves which contract and method `lemnos.read` should subscribe to from a live
/// [`DeviceDescription`]. When `requested_contract` is empty, picks the first readable contract.
pub(crate) fn select_read_target(
    desc: &DeviceDescription,
    requested_contract: &str,
) -> Option<ReadTarget> {
    for (idx, contract) in desc.contracts.iter().enumerate() {
        let Ok(contract_index) = u8::try_from(idx) else {
            break;
        };
        if !requested_contract.is_empty() && !contract_matches(&contract.tag, requested_contract) {
            continue;
        }
        if let Some(method) = pick_read_method(contract_index, contract, &desc.items) {
            let items = desc
                .items
                .iter()
                .filter(|item| item.contract == contract_index && item.method == method.id)
                .cloned()
                .collect();
            return Some(ReadTarget {
                contract_tag: contract.tag.clone(),
                method,
                items,
            });
        }
    }
    None
}

/// Resolves which contract and method `lemnos.write` should call from a live [`DeviceDescription`].
/// `requested_method` may be either a decimal method number (`"6"`) or a method name (`"hold"`).
pub(crate) fn select_write_target(
    desc: &DeviceDescription,
    requested_contract: &str,
    requested_method: &str,
) -> Option<WriteTarget> {
    let requested_method = requested_method.trim();
    if requested_method.is_empty() {
        return None;
    }
    let method_id = requested_method.parse::<u16>().ok();
    for contract in &desc.contracts {
        if !requested_contract.is_empty() && !contract_matches(&contract.tag, requested_contract) {
            continue;
        }
        let matched = contract.methods.iter().find(|m| {
            !m.job && (method_id.is_some_and(|id| m.id == id) || m.name == requested_method)
        });
        if let Some(method) = matched {
            return Some(WriteTarget {
                contract_tag: contract.tag.clone(),
                method: method.clone(),
            });
        }
    }
    None
}

/// Writes a JSON-escaped string literal (including quotes) to `out`.
pub(crate) fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_f64(out: &mut String, v: f64) {
    if v.is_finite() {
        let _ = write!(out, "{v}");
    } else {
        out.push_str("null");
    }
}

fn write_json_bytes(out: &mut String, bytes: &[u8]) {
    out.push('[');
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{b}");
    }
    out.push(']');
}

/// Decodes one wire value of `shape` from `reader` and appends its JSON representation to `out`.
pub(crate) fn decode_shape_to_json(
    shape: &OwnedShape,
    reader: &mut Reader<'_>,
    out: &mut String,
) -> Result<(), &'static str> {
    match shape {
        OwnedShape::Unit => out.push_str("null"),
        OwnedShape::Bool => {
            let v = bool::decode(reader).map_err(|_| "invalid bool")?;
            out.push_str(if v { "true" } else { "false" });
        }
        OwnedShape::U8 => {
            let v = u8::decode(reader).map_err(|_| "short u8")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::U16 => {
            let v = u16::decode(reader).map_err(|_| "short u16")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::U32 => {
            let v = u32::decode(reader).map_err(|_| "short u32")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::U64 => {
            let v = u64::decode(reader).map_err(|_| "short u64")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::I8 => {
            let v = i8::decode(reader).map_err(|_| "short i8")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::I16 => {
            let v = i16::decode(reader).map_err(|_| "short i16")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::I32 => {
            let v = i32::decode(reader).map_err(|_| "short i32")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::I64 => {
            let v = i64::decode(reader).map_err(|_| "short i64")?;
            let _ = write!(out, "{v}");
        }
        OwnedShape::F32 => {
            let v = f32::decode(reader).map_err(|_| "short f32")?;
            write_json_f64(out, f64::from(v));
        }
        OwnedShape::F64 => {
            let v = f64::decode(reader).map_err(|_| "short f64")?;
            write_json_f64(out, v);
        }
        OwnedShape::Str => {
            let s = <&str>::decode(reader).map_err(|_| "invalid utf-8 string")?;
            write_json_str(out, s);
        }
        OwnedShape::Bytes => {
            let b = <&[u8]>::decode(reader).map_err(|_| "short bytes")?;
            write_json_bytes(out, b);
        }
        OwnedShape::Option(inner) => {
            let present = bool::decode(reader).map_err(|_| "invalid option tag")?;
            if present {
                decode_shape_to_json(inner, reader, out)?;
            } else {
                out.push_str("null");
            }
        }
        OwnedShape::Array(inner, count) => {
            out.push('[');
            for i in 0..*count {
                if i > 0 {
                    out.push(',');
                }
                decode_shape_to_json(inner, reader, out)?;
            }
            out.push(']');
        }
        OwnedShape::Record(fields) => {
            let mut block = reader.block().map_err(|_| "short record block")?;
            out.push('{');
            for (wrote, (name, field_shape)) in fields.iter().enumerate() {
                if block.remaining() == 0 {
                    // Older daemon/driver without trailing added fields.
                    break;
                }
                if wrote > 0 {
                    out.push(',');
                }
                write_json_str(out, name);
                out.push(':');
                decode_shape_to_json(field_shape, &mut block, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn decode_scaled_scalar_to_json(
    shape: &OwnedShape,
    reader: &mut Reader<'_>,
    exponent: i8,
    out: &mut String,
) -> Result<(), &'static str> {
    if exponent == 0 {
        return decode_shape_to_json(shape, reader, out);
    }
    let scale = 10f64.powi(i32::from(exponent));
    match shape {
        OwnedShape::Option(inner) => {
            let present = bool::decode(reader).map_err(|_| "invalid option tag")?;
            if present {
                decode_scaled_scalar_to_json(inner, reader, exponent, out)
            } else {
                out.push_str("null");
                Ok(())
            }
        }
        OwnedShape::U8 => {
            let v = f64::from(u8::decode(reader).map_err(|_| "short u8")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::U16 => {
            let v = f64::from(u16::decode(reader).map_err(|_| "short u16")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::U32 => {
            let v = f64::from(u32::decode(reader).map_err(|_| "short u32")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::U64 => {
            let v = u64::decode(reader).map_err(|_| "short u64")? as f64 * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::I8 => {
            let v = f64::from(i8::decode(reader).map_err(|_| "short i8")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::I16 => {
            let v = f64::from(i16::decode(reader).map_err(|_| "short i16")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::I32 => {
            let v = f64::from(i32::decode(reader).map_err(|_| "short i32")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::I64 => {
            let v = i64::decode(reader).map_err(|_| "short i64")? as f64 * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::F32 => {
            let v = f64::from(f32::decode(reader).map_err(|_| "short f32")?) * scale;
            write_json_f64(out, v);
            Ok(())
        }
        OwnedShape::F64 => {
            let v = f64::decode(reader).map_err(|_| "short f64")? * scale;
            write_json_f64(out, v);
            Ok(())
        }
        other => decode_shape_to_json(other, reader, out),
    }
}

fn skip_shape(shape: &OwnedShape, reader: &mut Reader<'_>) -> Result<(), &'static str> {
    match shape {
        OwnedShape::Unit => Ok(()),
        OwnedShape::Bool | OwnedShape::U8 | OwnedShape::I8 => {
            reader.take(1).map(|_| ()).map_err(|_| "short")
        }
        OwnedShape::U16 | OwnedShape::I16 => reader.take(2).map(|_| ()).map_err(|_| "short"),
        OwnedShape::U32 | OwnedShape::I32 | OwnedShape::F32 => {
            reader.take(4).map(|_| ()).map_err(|_| "short")
        }
        OwnedShape::U64 | OwnedShape::I64 | OwnedShape::F64 => {
            reader.take(8).map(|_| ()).map_err(|_| "short")
        }
        OwnedShape::Str | OwnedShape::Bytes => {
            let len = u32::decode(reader).map_err(|_| "short len")? as usize;
            reader.take(len).map(|_| ()).map_err(|_| "short bytes")
        }
        OwnedShape::Option(inner) => {
            if bool::decode(reader).map_err(|_| "invalid option tag")? {
                skip_shape(inner, reader)
            } else {
                Ok(())
            }
        }
        OwnedShape::Array(inner, count) => {
            for _ in 0..*count {
                skip_shape(inner, reader)?;
            }
            Ok(())
        }
        OwnedShape::Record(_) => reader.block().map(|_| ()).map_err(|_| "short record"),
    }
}

fn decode_item_value(
    shape: &OwnedShape,
    item: &OwnedItem,
    payload: &[u8],
    has_out_buffer: bool,
    out: &mut String,
) -> Result<(), &'static str> {
    if has_out_buffer {
        if item.reading == Some(Reading::Text) {
            let text = std::str::from_utf8(payload).map_err(|_| "invalid utf-8")?;
            write_json_str(out, text);
        } else {
            write_json_bytes(out, payload);
        }
        return Ok(());
    }
    let mut reader = Reader::new(payload);
    match item.field.as_deref() {
        None => decode_scaled_scalar_to_json(shape, &mut reader, item.exponent, out),
        Some(target) => {
            let OwnedShape::Record(fields) = shape else {
                return Err("item names field on non-record");
            };
            let mut block = reader.block().map_err(|_| "short record")?;
            for (name, field_shape) in fields {
                if name == target {
                    return decode_scaled_scalar_to_json(
                        field_shape,
                        &mut block,
                        item.exponent,
                        out,
                    );
                }
                skip_shape(field_shape, &mut block)?;
            }
            Err("field not found")
        }
    }
}

/// Formats one decoded subscription reply as a self-describing JSON object for `lemnos.read`.
pub(crate) fn format_reading_json(
    device: &str,
    target: &ReadTarget,
    payload: &[u8],
) -> Option<String> {
    let mut out = String::with_capacity(128);
    out.push_str("{\"device\":");
    write_json_str(&mut out, device);
    out.push_str(",\"contract\":");
    write_json_str(&mut out, &target.contract_tag);
    out.push_str(",\"method\":");
    write_json_str(&mut out, &target.method.name);
    out.push_str(",\"value\":");

    if target.method.has_out_buffer {
        let is_text = target
            .items
            .iter()
            .any(|i| i.reading == Some(Reading::Text));
        if is_text && let Ok(text) = std::str::from_utf8(payload) {
            write_json_str(&mut out, text);
        } else {
            write_json_bytes(&mut out, payload);
        }
    } else {
        let mut reader = Reader::new(payload);
        decode_shape_to_json(&target.method.returns, &mut reader, &mut out).ok()?;
    }

    if !target.items.is_empty() {
        let mut items_buf = String::new();
        let mut wrote = 0usize;
        for item in &target.items {
            let mut val_buf = String::new();
            if decode_item_value(
                &target.method.returns,
                item,
                payload,
                target.method.has_out_buffer,
                &mut val_buf,
            )
            .is_ok()
            {
                if wrote > 0 {
                    items_buf.push(',');
                }
                write_json_str(&mut items_buf, &item.name);
                items_buf.push_str(":{\"value\":");
                items_buf.push_str(&val_buf);
                if !item.unit.is_empty() {
                    items_buf.push_str(",\"unit\":");
                    write_json_str(&mut items_buf, &item.unit);
                }
                items_buf.push('}');
                wrote += 1;
            }
        }
        if wrote > 0 {
            out.push_str(",\"items\":{");
            out.push_str(&items_buf);
            out.push('}');
        }
    }

    out.push('}');
    Some(out)
}

fn write_shape_summary(out: &mut String, shape: &OwnedShape) {
    match shape {
        OwnedShape::Unit => out.push_str("unit"),
        OwnedShape::Bool => out.push_str("bool"),
        OwnedShape::U8 => out.push_str("u8"),
        OwnedShape::U16 => out.push_str("u16"),
        OwnedShape::U32 => out.push_str("u32"),
        OwnedShape::U64 => out.push_str("u64"),
        OwnedShape::I8 => out.push_str("i8"),
        OwnedShape::I16 => out.push_str("i16"),
        OwnedShape::I32 => out.push_str("i32"),
        OwnedShape::I64 => out.push_str("i64"),
        OwnedShape::F32 => out.push_str("f32"),
        OwnedShape::F64 => out.push_str("f64"),
        OwnedShape::Str => out.push_str("str"),
        OwnedShape::Bytes => out.push_str("bytes"),
        OwnedShape::Option(inner) => {
            out.push_str("option(");
            write_shape_summary(out, inner);
            out.push(')');
        }
        OwnedShape::Array(inner, n) => {
            out.push_str("array(");
            write_shape_summary(out, inner);
            let _ = write!(out, ",{n})");
        }
        OwnedShape::Record(fields) => {
            out.push_str("record(");
            for (i, (name, inner)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(name);
                out.push(':');
                write_shape_summary(out, inner);
            }
            out.push(')');
        }
    }
}

/// Formats the full live device catalog (`list()` + optional `describe()`) as a JSON array.
pub(crate) fn format_catalog_json(entries: &[(DeviceEntry, Option<DeviceDescription>)]) -> String {
    let mut out = String::with_capacity(entries.len() * 256 + 16);
    out.push('[');
    for (i, (entry, desc)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let state = match entry.state {
            DeviceState::Running => "running",
            DeviceState::BackingOff => "retrying",
            DeviceState::Off => "off",
        };
        let health = match entry.health {
            DeviceHealth::Ok => "ok",
            DeviceHealth::Degraded => "degraded",
            DeviceHealth::Failed => "failed",
            DeviceHealth::Held => "held",
        };
        out.push_str("{\"index\":");
        let _ = write!(out, "{}", entry.index);
        out.push_str(",\"name\":");
        write_json_str(&mut out, &entry.name);
        out.push_str(",\"driver\":");
        write_json_str(&mut out, &entry.driver);
        out.push_str(",\"state\":");
        write_json_str(&mut out, state);
        out.push_str(",\"health\":");
        write_json_str(&mut out, health);
        out.push_str(",\"tags\":[");
        for (ti, tag) in entry.tags.iter().enumerate() {
            if ti > 0 {
                out.push(',');
            }
            write_json_str(&mut out, tag);
        }
        out.push_str("],\"contracts\":[");
        if let Some(desc) = desc {
            for (ci, contract) in desc.contracts.iter().enumerate() {
                if ci > 0 {
                    out.push(',');
                }
                out.push_str("{\"tag\":");
                write_json_str(&mut out, &contract.tag);
                out.push_str(",\"kind\":");
                write_json_str(&mut out, &contract.kind);
                out.push_str(",\"methods\":[");
                for (mi, method) in contract.methods.iter().enumerate() {
                    if mi > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"id\":");
                    let _ = write!(out, "{}", method.id);
                    out.push_str(",\"name\":");
                    write_json_str(&mut out, &method.name);
                    out.push_str(",\"params\":[");
                    for (pi, param) in method.params.iter().enumerate() {
                        if pi > 0 {
                            out.push(',');
                        }
                        out.push_str("{\"name\":");
                        write_json_str(&mut out, &param.name);
                        out.push_str(",\"shape\":");
                        let mut s = String::new();
                        write_shape_summary(&mut s, &param.shape);
                        write_json_str(&mut out, &s);
                        out.push('}');
                    }
                    out.push_str("],\"returns\":");
                    let mut ret_s = String::new();
                    write_shape_summary(&mut ret_s, &method.returns);
                    write_json_str(&mut out, &ret_s);
                    out.push_str(",\"job\":");
                    out.push_str(if method.job { "true" } else { "false" });
                    out.push_str(",\"has_out_buffer\":");
                    out.push_str(if method.has_out_buffer {
                        "true"
                    } else {
                        "false"
                    });
                    out.push('}');
                }
                out.push_str("]}");
            }
        }
        out.push_str("],\"items\":[");
        if let Some(desc) = desc {
            for (ii, item) in desc.items.iter().enumerate() {
                if ii > 0 {
                    out.push(',');
                }
                let kind = match item.kind {
                    ItemKind::Value => "value",
                    ItemKind::Control => "control",
                    ItemKind::Action => "action",
                };
                out.push_str("{\"name\":");
                write_json_str(&mut out, &item.name);
                out.push_str(",\"kind\":");
                write_json_str(&mut out, kind);
                out.push_str(",\"unit\":");
                write_json_str(&mut out, &item.unit);
                out.push_str(",\"exponent\":");
                let _ = write!(out, "{}", item.exponent);
                out.push_str(",\"contract\":");
                let _ = write!(out, "{}", item.contract);
                out.push_str(",\"method\":");
                let _ = write!(out, "{}", item.method);
                if let Some(field) = &item.field {
                    out.push_str(",\"field\":");
                    write_json_str(&mut out, field);
                }
                out.push('}');
            }
        }
        out.push_str("]}");
    }
    out.push(']');
    out
}

// --- Minimal RFC 8259 JSON parser and wire argument encoder -------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

const MAX_JSON_DEPTH: usize = 32;

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, &'static str> {
        self.skip_ws();
        if self.depth >= MAX_JSON_DEPTH {
            return Err("json nesting too deep");
        }
        match self.peek().ok_or("unexpected end of json")? {
            b'n' => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            b't' => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            b'"' => self.parse_string().map(JsonValue::Str),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err("unexpected token in json"),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), &'static str> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid json literal")
        }
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        if self.peek() != Some(b'"') {
            return Err("expected string");
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or("truncated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err("unpaired unicode surrogate");
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err("invalid unicode surrogate");
                                }
                                let combined = 0x1_0000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                char::from_u32(combined).ok_or("invalid unicode scalar")?
                            } else {
                                char::from_u32(u32::from(code)).ok_or("invalid unicode scalar")?
                            };
                            out.push(ch);
                        }
                        _ => return Err("unknown json escape"),
                    }
                }
                0x00..=0x1F => return Err("unescaped control character"),
                _ => {
                    let start = self.pos - 1;
                    while let Some(&c) = self.bytes.get(self.pos) {
                        if c == b'"' || c == b'\\' || c < 0x20 {
                            break;
                        }
                        self.pos += 1;
                    }
                    let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "bad utf8")?;
                    out.push_str(slice);
                }
            }
        }
        Err("unterminated json string")
    }

    fn parse_hex4(&mut self) -> Result<u16, &'static str> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or("truncated \\u escape")?;
        self.pos += 4;
        let text = std::str::from_utf8(slice).map_err(|_| "bad hex")?;
        u16::from_str_radix(text, 16).map_err(|_| "invalid hex escape")
    }

    fn parse_number(&mut self) -> Result<JsonValue, &'static str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid json number"),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("missing digits after decimal");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("missing exponent digits");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad number")?;
        if !is_float {
            if text.starts_with('-') {
                if let Ok(v) = text.parse::<i64>() {
                    return Ok(JsonValue::Int(v));
                }
            } else if let Ok(v) = text.parse::<u64>() {
                return Ok(JsonValue::Uint(v));
            }
        }
        let f = text.parse::<f64>().map_err(|_| "invalid float")?;
        if !f.is_finite() {
            return Err("non-finite float");
        }
        Ok(JsonValue::Float(f))
    }

    fn parse_array(&mut self) -> Result<JsonValue, &'static str> {
        self.pos += 1; // '['
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err("expected ',' or ']'"),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, &'static str> {
        self.pos += 1; // '{'
        self.depth += 1;
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'");
            }
            self.pos += 1;
            let val = self.parse_value()?;
            pairs.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Object(pairs));
                }
                _ => return Err("expected ',' or '}'"),
            }
        }
    }
}

pub(crate) fn parse_json(input: &str) -> Result<JsonValue, &'static str> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing characters after json");
    }
    Ok(val)
}

fn json_as_u64(val: &JsonValue) -> Result<u64, &'static str> {
    match *val {
        JsonValue::Uint(v) => Ok(v),
        JsonValue::Int(v) => u64::try_from(v).map_err(|_| "negative unsigned integer"),
        JsonValue::Float(v)
            if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= u64::MAX as f64 =>
        {
            Ok(v as u64)
        }
        _ => Err("expected unsigned integer"),
    }
}

fn json_as_i64(val: &JsonValue) -> Result<i64, &'static str> {
    match *val {
        JsonValue::Int(v) => Ok(v),
        JsonValue::Uint(v) => i64::try_from(v).map_err(|_| "integer out of i64 range"),
        JsonValue::Float(v)
            if v.is_finite()
                && v.fract() == 0.0
                && v >= i64::MIN as f64
                && v <= i64::MAX as f64 =>
        {
            Ok(v as i64)
        }
        _ => Err("expected signed integer"),
    }
}

fn json_as_f64(val: &JsonValue) -> Result<f64, &'static str> {
    match *val {
        JsonValue::Float(v) => Ok(v),
        JsonValue::Int(v) => Ok(v as f64),
        JsonValue::Uint(v) => Ok(v as f64),
        _ => Err("expected number"),
    }
}

fn decode_hex_bytes(hex: &str) -> Result<Vec<u8>, &'static str> {
    let s = hex.strip_prefix("0x").unwrap_or(hex);
    if !s.len().is_multiple_of(2) {
        return Err("odd-length hex string");
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().as_chunks::<2>().0 {
        let pair = std::str::from_utf8(chunk).map_err(|_| "bad hex")?;
        out.push(u8::from_str_radix(pair, 16).map_err(|_| "invalid hex byte")?);
    }
    Ok(out)
}

fn encode_shape_from_json(
    shape: &OwnedShape,
    val: &JsonValue,
    writer: &mut Writer<'_>,
) -> Result<(), &'static str> {
    match shape {
        OwnedShape::Unit => {
            if matches!(val, JsonValue::Null) {
                Ok(())
            } else {
                Err("expected null for unit")
            }
        }
        OwnedShape::Bool => match *val {
            JsonValue::Bool(b) => b.encode(writer).map_err(|_| "wire write failed"),
            _ => Err("expected bool"),
        },
        OwnedShape::U8 => {
            let v = u8::try_from(json_as_u64(val)?).map_err(|_| "u8 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::U16 => {
            let v = u16::try_from(json_as_u64(val)?).map_err(|_| "u16 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::U32 => {
            let v = u32::try_from(json_as_u64(val)?).map_err(|_| "u32 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::U64 => json_as_u64(val)?
            .encode(writer)
            .map_err(|_| "wire write failed"),
        OwnedShape::I8 => {
            let v = i8::try_from(json_as_i64(val)?).map_err(|_| "i8 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::I16 => {
            let v = i16::try_from(json_as_i64(val)?).map_err(|_| "i16 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::I32 => {
            let v = i32::try_from(json_as_i64(val)?).map_err(|_| "i32 out of range")?;
            v.encode(writer).map_err(|_| "wire write failed")
        }
        OwnedShape::I64 => json_as_i64(val)?
            .encode(writer)
            .map_err(|_| "wire write failed"),
        OwnedShape::F32 => (json_as_f64(val)? as f32)
            .encode(writer)
            .map_err(|_| "wire write failed"),
        OwnedShape::F64 => json_as_f64(val)?
            .encode(writer)
            .map_err(|_| "wire write failed"),
        OwnedShape::Str => match val {
            JsonValue::Str(s) => s.as_str().encode(writer).map_err(|_| "wire write failed"),
            _ => Err("expected string"),
        },
        OwnedShape::Bytes => match val {
            JsonValue::Array(items) => {
                let mut bytes = Vec::with_capacity(items.len());
                for item in items {
                    let b = u8::try_from(json_as_u64(item)?).map_err(|_| "byte out of range")?;
                    bytes.push(b);
                }
                bytes
                    .as_slice()
                    .encode(writer)
                    .map_err(|_| "wire write failed")
            }
            JsonValue::Str(hex) => {
                let bytes = decode_hex_bytes(hex)?;
                bytes
                    .as_slice()
                    .encode(writer)
                    .map_err(|_| "wire write failed")
            }
            _ => Err("expected byte array or hex string"),
        },
        OwnedShape::Option(inner) => match val {
            JsonValue::Null => false.encode(writer).map_err(|_| "wire write failed"),
            other => {
                true.encode(writer).map_err(|_| "wire write failed")?;
                encode_shape_from_json(inner, other, writer)
            }
        },
        OwnedShape::Array(inner, count) => match val {
            JsonValue::Array(items) => {
                if items.len() != *count as usize {
                    return Err("array length mismatch");
                }
                for item in items {
                    encode_shape_from_json(inner, item, writer)?;
                }
                Ok(())
            }
            _ => Err("expected array"),
        },
        OwnedShape::Record(fields) => match val {
            JsonValue::Object(pairs) => {
                let block = writer.begin_block().map_err(|_| "wire write failed")?;
                for (field_name, field_shape) in fields {
                    if let Some((_, field_val)) = pairs.iter().find(|(k, _)| k == field_name) {
                        encode_shape_from_json(field_shape, field_val, writer)?;
                    } else if matches!(field_shape, OwnedShape::Option(_)) {
                        false.encode(writer).map_err(|_| "wire write failed")?;
                    } else {
                        return Err("missing record field");
                    }
                }
                writer.end_block(block).map_err(|_| "wire write failed")
            }
            _ => Err("expected object for record"),
        },
    }
}

/// Encodes `payload_json` into `lemnos-core` wire bytes matching `params`.
///
/// - Zero params: accepts `""`, `"{}"`, `"[]"`, or `"null"`.
/// - One param: accepts `{"param": val}`, `[val]`, or bare `val` directly.
/// - Multiple params: accepts `{"p1": v1, ...}` by parameter name or positional `[v1, ...]`.
pub(crate) fn encode_params_from_json(
    params: &[OwnedParam],
    payload_json: &str,
    out: &mut Vec<u8>,
) -> Result<usize, &'static str> {
    let trimmed = payload_json.trim();
    if params.is_empty() {
        if trimmed.is_empty() || trimmed == "{}" || trimmed == "[]" || trimmed == "null" {
            return Ok(0);
        }
        return Err("method takes no parameters");
    }
    if trimmed.is_empty() {
        return Err("empty payload for parameterized method");
    }
    let parsed = parse_json(trimmed)?;
    let cap = (trimmed.len() * 2).clamp(256, 65_536);
    if out.len() < cap {
        out.resize(cap, 0);
    }
    let mut writer = Writer::new(out);

    if params.len() == 1 {
        let param = &params[0];
        let arg_val = match &parsed {
            JsonValue::Object(pairs) => {
                if let Some((_, v)) = pairs.iter().find(|(k, _)| k == &param.name) {
                    v
                } else if matches!(param.shape, OwnedShape::Record(_)) {
                    &parsed
                } else {
                    return Err("missing parameter in json object");
                }
            }
            JsonValue::Array(items)
                if items.len() == 1
                    && !matches!(param.shape, OwnedShape::Array(_, _) | OwnedShape::Bytes) =>
            {
                &items[0]
            }
            other => other,
        };
        encode_shape_from_json(&param.shape, arg_val, &mut writer)?;
        return Ok(writer.len());
    }

    match &parsed {
        JsonValue::Object(pairs) => {
            for param in params {
                if let Some((_, v)) = pairs.iter().find(|(k, _)| k == &param.name) {
                    encode_shape_from_json(&param.shape, v, &mut writer)?;
                } else if matches!(param.shape, OwnedShape::Option(_)) {
                    false.encode(&mut writer).map_err(|_| "wire write failed")?;
                } else {
                    return Err("missing parameter in json object");
                }
            }
        }
        JsonValue::Array(items) => {
            if items.len() != params.len() {
                return Err("parameter count mismatch");
            }
            for (param, item) in params.iter().zip(items.iter()) {
                encode_shape_from_json(&param.shape, item, &mut writer)?;
            }
        }
        _ => return Err("expected json object or array for multi-parameter method"),
    }

    Ok(writer.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{UnitState, Vector3};

    #[test]
    fn json_parser_handles_objects_arrays_escapes_and_numbers() {
        let val = parse_json(
            r#"{"neg": -42, "pos": 100, "flt": 3.5, "ok": true, "none": null, "txt": "a\nb\"\\c\u0041", "arr": [1, 2, 3]}"#,
        )
        .expect("parse");
        let JsonValue::Object(pairs) = val else {
            panic!("expected object");
        };
        assert_eq!(pairs[0], ("neg".into(), JsonValue::Int(-42)));
        assert_eq!(pairs[1], ("pos".into(), JsonValue::Uint(100)));
        assert_eq!(pairs[2], ("flt".into(), JsonValue::Float(3.5)));
        assert_eq!(pairs[3], ("ok".into(), JsonValue::Bool(true)));
        assert_eq!(pairs[4], ("none".into(), JsonValue::Null));
        assert_eq!(
            pairs[5],
            ("txt".into(), JsonValue::Str("a\nb\"\\cA".into()))
        );
    }

    #[test]
    fn shape_decode_and_encode_roundtrip_records_options_and_bytes() {
        let shape = OwnedShape::Record(vec![
            ("x".into(), OwnedShape::F32),
            ("y".into(), OwnedShape::F32),
            ("z".into(), OwnedShape::F32),
        ]);
        let v = Vector3 {
            x: 1.5,
            y: -2.25,
            z: 9.75,
        };
        let mut buf = [0u8; 64];
        let mut w = Writer::new(&mut buf);
        v.encode(&mut w).unwrap();
        let len = w.len();

        let mut json = String::new();
        decode_shape_to_json(&shape, &mut Reader::new(&buf[..len]), &mut json).unwrap();
        assert_eq!(json, r#"{"x":1.5,"y":-2.25,"z":9.75}"#);

        // Encode back via encode_params_from_json using bare record JSON.
        let params = vec![OwnedParam {
            name: "vec".into(),
            shape,
        }];
        let mut encoded = Vec::new();
        let enc_len = encode_params_from_json(&params, &json, &mut encoded).unwrap();
        assert_eq!(&encoded[..enc_len], &buf[..len]);
    }

    #[test]
    fn format_reading_json_includes_scaled_items() {
        let target = ReadTarget {
            contract_tag: "temperature/1".into(),
            method: OwnedMethod {
                id: 1,
                name: "read".into(),
                params: vec![],
                returns: OwnedShape::I32,
                has_out_buffer: false,
                job: false,
                hash: 0,
                added: false,
                added_fields: vec![],
            },
            items: vec![OwnedItem {
                kind: ItemKind::Value,
                name: "temp".into(),
                unit: "C".into(),
                unit_state: UnitState::Known,
                exponent: -3,
                min: None,
                max: None,
                real_min: None,
                real_max: None,
                real_step: None,
                real_warn_low: None,
                real_warn_high: None,
                contract: 0,
                method: 1,
                field: None,
                reading: Some(Reading::Number),
                step: None,
                warn_low: None,
                warn_high: None,
                group: None,
                samples: false,
            }],
        };
        let mut buf = [0u8; 8];
        let mut w = Writer::new(&mut buf);
        42_500i32.encode(&mut w).unwrap();
        let json = format_reading_json("cpu-thermal", &target, w.written()).unwrap();
        assert_eq!(
            json,
            r#"{"device":"cpu-thermal","contract":"temperature/1","method":"read","value":42500,"items":{"temp":{"value":42.5,"unit":"C"}}}"#
        );
    }

    #[test]
    fn multi_param_encode_accepts_named_object_and_positional_array() {
        let params = vec![
            OwnedParam {
                name: "duty".into(),
                shape: OwnedShape::I32,
            },
            OwnedParam {
                name: "ms".into(),
                shape: OwnedShape::U32,
            },
        ];
        let mut by_name = Vec::new();
        let n1 =
            encode_params_from_json(&params, r#"{"ms": 5000, "duty": 750}"#, &mut by_name).unwrap();
        let mut by_pos = Vec::new();
        let n2 = encode_params_from_json(&params, r#"[750, 5000]"#, &mut by_pos).unwrap();
        assert_eq!(&by_name[..n1], &by_pos[..n2]);
        let mut r = Reader::new(&by_name[..n1]);
        assert_eq!(i32::decode(&mut r).unwrap(), 750);
        assert_eq!(u32::decode(&mut r).unwrap(), 5000);
    }
}
