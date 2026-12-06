//! A device's description as text, format version 1 (`docs/daemon.md`, "The description through
//! `.call`"). Each function here writes one record, without its newline, into any
//! [`core::fmt::Write`]. lemnosd's bridge (`lemnos_orion::description::render`) and a board with
//! no operating system (`lemnos_host_static::Table::write_description`) write their records with
//! these same functions, so a description reads the same from either.
//!
//! Nothing here allocates. A text value is escaped as it is written. [`Bounded`] holds a whole
//! text to the format's line and text bounds as it is written.

use core::fmt::{self, Display, Write};

use crate::{
    Description, Item, ItemKind, Manifest, MethodId, MethodInfo, Reading, Shape, UnitState,
};

/// The first line of every description: the format's version.
pub const VERSION_LINE: &str = "describe 1";
/// The most text a reader takes.
pub const MAX_TEXT: usize = 60 * 1024;
/// The longest line a reader takes, in bytes, without its newline.
pub const MAX_LINE: usize = 4 * 1024;
/// The most records a reader takes, the version line excluded.
pub const MAX_RECORDS: usize = 4096;
/// The most keys a record holds.
pub const MAX_KEYS: usize = 64;
/// The most `contract` records.
pub const MAX_CONTRACTS: usize = 256;
/// The most `method` records.
pub const MAX_METHODS: usize = 2048;
/// The most `item` records.
pub const MAX_ITEMS: usize = 2048;
/// The most `job` records: the host's limit on open jobs.
pub const MAX_JOBS: usize = 64;

/// Why a description could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// A text value holds this control character, which the format has no escape for.
    Control(char),
    /// The text passes a bound: a line over [`MAX_LINE`] bytes (`"line"`), a text over
    /// [`MAX_TEXT`] (`"text"`), or more records of a kind than a reader takes (`"contracts"`,
    /// `"methods"`, `"items"`, `"records"`).
    Bound(&'static str),
    /// The sink took no more.
    Sink,
}

impl From<fmt::Error> for Refused {
    fn from(_: fmt::Error) -> Self {
        Self::Sink
    }
}

impl Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control(c) => write!(
                f,
                "a text value holds the control character {c:?}, which the format has no escape for"
            ),
            Self::Bound("line") => write!(
                f,
                "a line passes {MAX_LINE} bytes; the description is refused whole"
            ),
            Self::Bound("text") => write!(
                f,
                "the text passes {MAX_TEXT} bytes; the description is refused whole, never cut"
            ),
            Self::Bound(what) => write!(
                f,
                "the description has more {what} than a reader takes; it is refused whole, never cut"
            ),
            Self::Sink => f.write_str("the description did not fit where it was written"),
        }
    }
}

/// Writes through to `out`, escaping as the format's quotes ask. A control character with no
/// escape stops the write and is kept in `bad`.
struct Escaping<'a, W: ?Sized> {
    out: &'a mut W,
    bad: Option<char>,
}

impl<W: Write + ?Sized> Write for Escaping<'_, W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut from = 0;
        for (at, c) in text.char_indices() {
            let escape = match c {
                '\\' => "\\\\",
                '"' => "\\\"",
                '\n' => "\\n",
                '\r' => "\\r",
                '\t' => "\\t",
                c if c.is_control() => {
                    self.bad = Some(c);
                    return Err(fmt::Error);
                }
                _ => continue,
            };
            self.out.write_str(&text[from..at])?;
            self.out.write_str(escape)?;
            from = at + c.len_utf8();
        }
        self.out.write_str(&text[from..])
    }
}

/// Writes `value` in the format's quotes.
fn quoted<W: Write + ?Sized>(out: &mut W, value: impl Display) -> Result<(), Refused> {
    out.write_char('"')?;
    let mut escaping = Escaping { out, bad: None };
    if write!(escaping, "{value}").is_err() {
        return Err(escaping.bad.map_or(Refused::Sink, Refused::Control));
    }
    out.write_char('"')?;
    Ok(())
}

/// Writes `text` in the format's quotes.
pub fn quote<W: Write + ?Sized>(out: &mut W, text: &str) -> Result<(), Refused> {
    quoted(out, text)
}

/// A text option: quoted, or the bare word `none` when it is not set.
fn option<W: Write + ?Sized>(out: &mut W, text: Option<&str>) -> Result<(), Refused> {
    match text {
        Some(text) => quoted(out, text),
        None => Ok(out.write_str("none")?),
    }
}

/// ` key=value`, when the value is given.
fn number<W: Write + ?Sized>(out: &mut W, key: &str, value: Option<impl Display>) -> fmt::Result {
    match value {
        Some(value) => write!(out, " {key}={value}"),
        None => Ok(()),
    }
}

/// ` key=value` for a real number, when it is given and finite, in its shortest form that reads
/// back to the same bits.
fn real<W: Write + ?Sized>(out: &mut W, key: &str, value: Option<f64>) -> fmt::Result {
    match value.filter(|v| v.is_finite()) {
        Some(value) => write!(out, " {key}={value:?}"),
        None => Ok(()),
    }
}

/// A shape as a person reads it: `u8`, `str?`, `[f32; 3]`, `{x: f32, y: f32}`.
#[derive(Debug, Clone, Copy)]
pub struct ShapeName<'a>(pub &'a Shape);

impl Display for ShapeName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Shape::Unit => f.write_str("()"),
            Shape::Bool => f.write_str("bool"),
            Shape::U8 => f.write_str("u8"),
            Shape::U16 => f.write_str("u16"),
            Shape::U32 => f.write_str("u32"),
            Shape::U64 => f.write_str("u64"),
            Shape::I8 => f.write_str("i8"),
            Shape::I16 => f.write_str("i16"),
            Shape::I32 => f.write_str("i32"),
            Shape::I64 => f.write_str("i64"),
            Shape::F32 => f.write_str("f32"),
            Shape::F64 => f.write_str("f64"),
            Shape::Str => f.write_str("str"),
            Shape::Bytes => f.write_str("bytes"),
            Shape::Option(inner) => write!(f, "{}?", ShapeName(inner)),
            Shape::Array(inner, n) => write!(f, "[{}; {n}]", ShapeName(inner)),
            Shape::Record(fields) => {
                f.write_str("{")?;
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}: {}", field.name, ShapeName(&field.shape))?;
                }
                f.write_str("}")
            }
        }
    }
}

/// The word for a device state as the wire numbers it: `0` running, `1` retrying, `2` off.
pub const fn state_name(state: Option<u8>) -> &'static str {
    match state {
        Some(0) => "running",
        Some(1) => "retrying",
        Some(2) => "off",
        _ => "unknown",
    }
}

/// What a `device` record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceRecord<'a> {
    pub generation: Option<u64>,
    pub lease_seconds: Option<u64>,
    pub label: &'a str,
    pub kind: &'a str,
    pub bus: &'a str,
    pub address: Option<u8>,
    pub location: &'a str,
    /// As the wire numbers it (see [`state_name`]).
    pub state: Option<u8>,
    pub reason: &'a str,
    pub live: bool,
    /// Why the device waits: `0` none, `1` absent, `2` failed.
    pub refusal: u8,
}

/// The `device` record.
pub fn device<W: Write + ?Sized>(out: &mut W, record: &DeviceRecord<'_>) -> Result<(), Refused> {
    out.write_str("device")?;
    number(out, "generation", record.generation)?;
    number(out, "lease_seconds", record.lease_seconds)?;
    out.write_str(" label=")?;
    quoted(out, record.label)?;
    out.write_str(" kind=")?;
    quoted(out, record.kind)?;
    out.write_str(" bus=")?;
    quoted(out, record.bus)?;
    match record.address {
        Some(address) => write!(out, " address={address:#04x}")?,
        None => out.write_str(" address=none")?,
    }
    out.write_str(" location=")?;
    quoted(out, record.location)?;
    write!(out, " state={} reason=", state_name(record.state))?;
    quoted(out, record.reason)?;
    write!(out, " live={} refusal={}", record.live, record.refusal)?;
    Ok(())
}

/// A `contract` record: its position, tag, kind, base hash and how many methods follow for it.
pub fn contract<W: Write + ?Sized>(
    out: &mut W,
    index: usize,
    tag: &str,
    kind: &str,
    hash: u64,
    methods: usize,
) -> Result<(), Refused> {
    write!(out, "contract index={index} tag=")?;
    quoted(out, tag)?;
    out.write_str(" kind=")?;
    quoted(out, kind)?;
    write!(out, " hash={hash:#018x} methods={methods}")?;
    Ok(())
}

/// Each parameter as `name:shape`, joined by a space.
struct Params<P>(P);

impl<P, N, S> Display for Params<P>
where
    P: Iterator<Item = (N, S)> + Clone,
    N: Display,
    S: Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (name, shape)) in self.0.clone().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{name}:{shape}")?;
        }
        Ok(())
    }
}

/// What a `method` record says. `params` gives each parameter's name and shape; a shape is
/// anything that displays as the format's shape names do ([`ShapeName`] for a [`Shape`]).
#[derive(Debug, Clone, Copy)]
pub struct MethodRecord<'a, P, R> {
    pub contract: usize,
    pub id: u16,
    pub name: &'a str,
    pub params: P,
    pub returns: R,
    pub out_buffer: bool,
    pub job: bool,
}

/// A `method` record.
pub fn method<W, P, N, S, R>(out: &mut W, record: MethodRecord<'_, P, R>) -> Result<(), Refused>
where
    W: Write + ?Sized,
    P: Iterator<Item = (N, S)> + Clone,
    N: Display,
    S: Display,
    R: Display,
{
    write!(
        out,
        "method contract={} id={} name=",
        record.contract, record.id
    )?;
    quoted(out, record.name)?;
    out.write_str(" params=")?;
    quoted(out, Params(record.params))?;
    out.write_str(" returns=")?;
    quoted(out, record.returns)?;
    write!(out, " out_buffer={} job={}", record.out_buffer, record.job)?;
    Ok(())
}

/// What an `item` record says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ItemRecord<'a> {
    pub kind: ItemKind,
    pub name: &'a str,
    pub unit: &'a str,
    pub unit_state: UnitState,
    pub exponent: i8,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub real_min: Option<f64>,
    pub real_max: Option<f64>,
    pub real_step: Option<f64>,
    pub real_warn_low: Option<f64>,
    pub real_warn_high: Option<f64>,
    pub step: Option<i64>,
    pub warn_low: Option<i64>,
    pub warn_high: Option<i64>,
    pub contract: u8,
    pub method: u16,
    pub field: Option<&'a str>,
    pub reading: Option<Reading>,
    pub group: Option<&'a str>,
}

impl<'a> ItemRecord<'a> {
    /// The record of an item a driver described.
    pub fn of(item: &'a crate::Item) -> Self {
        Self {
            kind: item.kind,
            name: item.name,
            unit: item.unit.symbol(),
            unit_state: item.unit_state,
            exponent: item.exponent,
            min: item.min,
            max: item.max,
            real_min: item.real_min,
            real_max: item.real_max,
            real_step: item.real_step,
            real_warn_low: item.real_warn_low,
            real_warn_high: item.real_warn_high,
            step: item.step,
            warn_low: item.warn_low,
            warn_high: item.warn_high,
            contract: item.method.contract,
            method: item.method.method,
            field: item.field,
            reading: item.reading,
            group: item.group,
        }
    }
}

/// An `item` record.
pub fn item<W: Write + ?Sized>(out: &mut W, record: &ItemRecord<'_>) -> Result<(), Refused> {
    let kind = match record.kind {
        ItemKind::Value => "value",
        ItemKind::Control => "control",
        ItemKind::Action => "action",
    };
    let unit_state = match record.unit_state {
        UnitState::Known => "known",
        UnitState::Dimensionless => "dimensionless",
        UnitState::Unknown => "unknown",
    };
    let reading = match record.reading {
        Some(Reading::Number) => "number",
        Some(Reading::Range) => "range",
        Some(Reading::Switch) => "switch",
        Some(Reading::Text) => "text",
        Some(Reading::ColourArray) => "colour_array",
        Some(Reading::ThreeAxes) => "three_axes",
        Some(Reading::Events) => "events",
        None => "unknown",
    };
    write!(out, "item kind={kind} name=")?;
    quoted(out, record.name)?;
    out.write_str(" unit=")?;
    quoted(out, record.unit)?;
    write!(out, " unit_state={unit_state} exponent={}", record.exponent)?;
    number(out, "min", record.min)?;
    number(out, "max", record.max)?;
    real(out, "real_min", record.real_min)?;
    real(out, "real_max", record.real_max)?;
    real(out, "real_step", record.real_step)?;
    real(out, "real_warn_low", record.real_warn_low)?;
    real(out, "real_warn_high", record.real_warn_high)?;
    number(out, "step", record.step)?;
    number(out, "warn_low", record.warn_low)?;
    number(out, "warn_high", record.warn_high)?;
    write!(
        out,
        " contract={} method={} field=",
        record.contract, record.method
    )?;
    option(out, record.field)?;
    write!(out, " reading={reading} group=")?;
    option(out, record.group)?;
    Ok(())
}

/// A `job` record: `job id=0x1a2b00000003 state=running done=10 total=25 percent=40`.
pub fn job<W: Write + ?Sized>(
    out: &mut W,
    id: u64,
    done: u64,
    total: u64,
    percent: Option<u64>,
) -> Result<(), Refused> {
    write!(
        out,
        "job id={id:#x} state=running done={done} total={total}"
    )?;
    number(out, "percent", percent)?;
    Ok(())
}

/// A byte buffer to write a description into, for a firmware with no allocator. A write that does
/// not fit fails, so a description is never cut short in it.
#[derive(Debug)]
pub struct SliceSink<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> SliceSink<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    /// What has been written.
    pub fn text(&self) -> &str {
        // Only whole `str`s are ever copied in.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Write for SliceSink<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len.checked_add(text.len()).ok_or(fmt::Error)?;
        self.buf
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// A sink that holds a whole text to the format's bounds as it is written: a line longer than
/// [`MAX_LINE`] bytes or a text longer than [`MAX_TEXT`] fails the write, and [`Bounded::over`]
/// says which. A text that failed is not a description: discard what reached the sink.
#[derive(Debug)]
pub struct Bounded<W> {
    out: W,
    line: usize,
    total: usize,
    over: Option<&'static str>,
}

impl<W: Write> Bounded<W> {
    pub const fn new(out: W) -> Self {
        Self {
            out,
            line: 0,
            total: 0,
            over: None,
        }
    }

    /// The bound a write passed: `"line"` or `"text"`.
    pub const fn over(&self) -> Option<&'static str> {
        self.over
    }

    /// The bytes written so far.
    pub const fn len(&self) -> usize {
        self.total
    }

    pub const fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn into_inner(self) -> W {
        self.out
    }

    /// What a failed write means: a passed bound, or the sink itself.
    pub fn refusal(&self, error: Refused) -> Refused {
        match (error, self.over) {
            (Refused::Sink, Some(bound)) => Refused::Bound(bound),
            (error, _) => error,
        }
    }
}

impl<W: Write> Write for Bounded<W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.total += text.len();
        if self.total > MAX_TEXT {
            self.over = Some("text");
            return Err(fmt::Error);
        }
        let mut parts = text.split('\n');
        // The first part goes on the line already open; each newline closes a line.
        self.line += parts.next().map_or(0, str::len);
        for part in parts {
            if self.line > MAX_LINE {
                break;
            }
            self.line = part.len();
        }
        if self.line > MAX_LINE {
            self.over = Some("line");
            return Err(fmt::Error);
        }
        self.out.write_str(text)
    }
}

/// The kind a device gets from its contracts: the first one that is not `other`.
pub fn device_kind(manifest: &Manifest) -> &'static str {
    manifest
        .provides
        .iter()
        .map(|contract| contract.kind)
        .find(|kind| *kind != "other")
        .unwrap_or("other")
}

/// The reading an item shows as: the item's own, else its method's (the contract's), else one
/// its shape suggests: a control is a range, a switch a switch, a string text.
pub fn effective_reading(manifest: &Manifest, item: &Item) -> Reading {
    if let Some(reading) = item.reading {
        return reading;
    }
    let MethodId { contract, method } = item.method;
    let info = manifest
        .provides
        .get(usize::from(contract))
        .and_then(|c| c.methods.iter().find(|m| m.id == method));
    if let Some(reading) = info.and_then(|m| m.reading) {
        return reading;
    }
    if item.kind == ItemKind::Control {
        return Reading::Range;
    }
    shape_reading(info, item.field)
}

/// Whether an item reads a method its contract marks as the newest of a series of samples
/// ([`MethodInfo::samples`]): a value item only, as a control or an action is not followed.
pub fn item_samples(manifest: &Manifest, item: &Item) -> bool {
    let MethodId { contract, method } = item.method;
    item.kind == ItemKind::Value
        && manifest
            .provides
            .get(usize::from(contract))
            .and_then(|c| c.methods.iter().find(|m| m.id == method))
            .is_some_and(|m| m.samples)
}

fn shape_reading(info: Option<&MethodInfo>, field: Option<&str>) -> Reading {
    let Some(info) = info else {
        return Reading::Number;
    };
    let shape = match (&info.returns, field) {
        (Shape::Record(fields), Some(field)) => fields
            .iter()
            .find(|f| f.name == field)
            .map_or(&info.returns, |f| &f.shape),
        (shape, _) => shape,
    };
    match shape {
        Shape::Bool => Reading::Switch,
        Shape::Str => Reading::Text,
        _ => Reading::Number,
    }
}

/// What the host says about a device, next to what its driver says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header<'a> {
    /// The device's description generation, absent before it has one.
    pub generation: Option<u64>,
    /// The caller lease the bridge runs, absent when it is off.
    pub lease_seconds: Option<u64>,
    /// The board's label for the device, or its id.
    pub label: &'a str,
    /// The bus the board names for the device, empty when none.
    pub bus: &'a str,
    /// As the wire numbers it (see [`state_name`]).
    pub state: Option<u8>,
    pub reason: &'a str,
    /// Why the device waits: `0` none, `1` absent, `2` failed.
    pub refusal: u8,
}

/// Writes a whole description: the version line, then every record with its newline. The
/// contracts and methods are `manifest`'s. `running` is what the running driver described, and
/// `None` for a device that is not running: then the description has no items, no address and no
/// location, and says `live=false`. Returns the bytes written.
///
/// A description over a bound is refused, never cut: on an error, what reached `out` is not a
/// description and is to be discarded.
pub fn write_text<W: Write + ?Sized>(
    out: &mut W,
    header: &Header<'_>,
    manifest: &Manifest,
    running: Option<&Description>,
) -> Result<usize, Refused> {
    let methods: usize = manifest.provides.iter().map(|c| c.methods.len()).sum();
    let items = running.map_or(0, |d| d.items().count());
    for (count, max, what) in [
        (manifest.provides.len(), MAX_CONTRACTS, "contracts"),
        (methods, MAX_METHODS, "methods"),
        (items, MAX_ITEMS, "items"),
        (
            1 + manifest.provides.len() + methods + items,
            MAX_RECORDS,
            "records",
        ),
    ] {
        if count > max {
            return Err(Refused::Bound(what));
        }
    }
    let mut out = Bounded::new(out);
    let written = write_records(&mut out, header, manifest, running);
    match written {
        Ok(()) => Ok(out.len()),
        Err(error) => Err(out.refusal(error)),
    }
}

fn write_records<W: Write + ?Sized>(
    out: &mut Bounded<&mut W>,
    header: &Header<'_>,
    manifest: &Manifest,
    running: Option<&Description>,
) -> Result<(), Refused> {
    out.write_str(VERSION_LINE)?;
    out.write_char('\n')?;
    device(
        out,
        &DeviceRecord {
            generation: header.generation,
            lease_seconds: header.lease_seconds,
            label: header.label,
            kind: device_kind(manifest),
            bus: header.bus,
            address: running.and_then(Description::address),
            location: running.map_or("", Description::location),
            state: header.state,
            reason: header.reason,
            live: running.is_some(),
            refusal: header.refusal,
        },
    )?;
    out.write_char('\n')?;
    for (index, info) in manifest.provides.iter().enumerate() {
        contract(
            out,
            index,
            info.tag.as_str(),
            info.kind,
            crate::layout::contract_hash(info),
            info.methods.len(),
        )?;
        out.write_char('\n')?;
    }
    for (index, info) in manifest.provides.iter().enumerate() {
        for m in info.methods {
            method(
                out,
                MethodRecord {
                    contract: index,
                    id: m.id,
                    name: m.name,
                    params: m.params.iter().map(|p| (p.name, ShapeName(&p.shape))),
                    returns: ShapeName(&m.returns),
                    out_buffer: m.has_out_buffer,
                    job: m.job,
                },
            )?;
            out.write_char('\n')?;
        }
    }
    for found in running.into_iter().flat_map(Description::items) {
        let mut record = ItemRecord::of(found);
        record.reading = Some(effective_reading(manifest, found));
        item(out, &record)?;
        out.write_char('\n')?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;

    use super::*;
    use crate::Field;

    #[test]
    fn a_text_value_is_escaped_and_a_bare_control_character_refused() {
        let mut out = String::new();
        quote(&mut out, "a\\b\"c\nd\re\tf °").unwrap();
        assert_eq!(out, "\"a\\\\b\\\"c\\nd\\re\\tf °\"");
        let mut out = String::new();
        assert_eq!(quote(&mut out, "a\u{1}b"), Err(Refused::Control('\u{1}')));
        assert_eq!(quote(&mut out, "\u{7f}"), Err(Refused::Control('\u{7f}')));
    }

    #[test]
    fn shapes_are_named_as_a_person_reads_them() {
        static XY: [Field; 2] = [
            Field {
                name: "x",
                shape: Shape::F32,
                added: false,
            },
            Field {
                name: "y",
                shape: Shape::Option(&Shape::Str),
                added: false,
            },
        ];
        let mut out = String::new();
        write!(
            out,
            "{} {} {}",
            ShapeName(&Shape::Array(&Shape::U8, 4)),
            ShapeName(&Shape::Record(&XY)),
            ShapeName(&Shape::Unit)
        )
        .unwrap();
        assert_eq!(out, "[u8; 4] {x: f32, y: str?} ()");
    }

    #[test]
    fn bounded_refuses_a_long_line_and_a_long_text() {
        let line = "x".repeat(MAX_LINE);
        let mut out = Bounded::new(String::new());
        out.write_str(&line).unwrap();
        out.write_str("\n").unwrap();
        out.write_str(&line).unwrap();
        assert!(out.write_str("y").is_err());
        assert_eq!(out.over(), Some("line"));
        assert_eq!(out.refusal(Refused::Sink), Refused::Bound("line"));

        // A long line inside one write, between two newlines.
        let mut out = Bounded::new(String::new());
        let text = std::format!("a\n{line}y\nb");
        assert!(out.write_str(&text).is_err());
        assert_eq!(out.over(), Some("line"));

        let mut out = Bounded::new(String::new());
        let short = std::format!("{}\n", "z".repeat(1000));
        for _ in 0..(MAX_TEXT / short.len()) {
            out.write_str(&short).unwrap();
        }
        assert!(out.write_str(&short).is_err());
        assert_eq!(out.over(), Some("text"));
    }

    #[test]
    fn a_slice_sink_takes_what_fits_and_refuses_the_rest_whole() {
        let mut buf = [0u8; 8];
        let mut sink = SliceSink::new(&mut buf);
        sink.write_str("abcde").unwrap();
        assert!(sink.write_str("fghi").is_err());
        assert_eq!(sink.text(), "abcde");
        sink.write_str("fgh").unwrap();
        assert_eq!(sink.bytes(), b"abcdefgh");
    }
}
