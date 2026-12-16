//! The boot history: one line per boot, kept with the slot records (`lemnos/boots`).
//!
//! On the data partition it is `board/slots/boots`; when the state directory can't be written it
//! is also kept on the boot partition as `boot-history`, beside `trial-reason`, which the loader
//! never reads. The reader takes whichever copy holds the later boot. A boot writes one entry
//! (the kernel's boot id is in it, so a driver restarted within a boot writes none more), and a
//! trial's entry is rewritten once when the trial resolves.
//!
//! An entry is one line of ten space-separated fields, a value's whitespace replaced by `_`:
//! `<n> <utc> <slot> <outcome> <reset> <requested> <boot> <reason> <utc-unknown> <end>`. `outcome` is
//! `on-trial`, `confirmed`, `fell-back`, `power-lost` (the board started because its power was lost),
//! `previous-by-count` (the boot count started the previous slot) or `unknown`; `reset` is the raw reset reason (`none` when unreadable); `requested` is `by:<caller>` when the previous run asked for the restart through
//! `system.reboot`, else `-`. `reason` is why a trial fell back (the resolution's reason), or what the
//! boot found on `previous-by-count`, cut to [`MAX_FIELD`] bytes, else `-`. `utc-unknown` is `yes` when the board's clock was not known to
//! be set when the boot began (no RTC had set it and time sync had not), `no` when it was.
//! `end` is how the boot ended, written by the boot itself: [`END_SHORT`] from its start, [`END_UP`]
//! once it has run [`SETTLED`], [`END_STOPPED`] when the daemon stopped cleanly; any of them with
//! [`UV`] after it once the board saw its supply under voltage. A boot whose line still says
//! `short` when the next one starts ended with no clean stop within its first two minutes.
//! A line of the first seven fields, from before `reason` and `utc-unknown`, still reads: its
//! reason is `-` and its flag is not recorded ([`Entry::utc_unknown`] is `None`). A line of nine,
//! from before `end`, reads with `end` `-`: not known.
//! [`render_json`] is the same entries as a JSON array. Nothing secret is stored.
//!
//! The file is served as the named file `lemnos/boots`, bounded by [`FILE_BOUND`]. Every free-text
//! field is cut to [`MAX_FIELD`] bytes, so a line is at most [`MAX_LINE`] bytes and the most boots
//! the history can keep is [`MAX_KEEP`]: the board file's `boots_keep` is refused above it, by
//! [`KEEP_REFUSAL`].

use std::fs;
use std::io;
use std::path::PathBuf;

use crate::json::quoted;
use crate::store::{Layout, now_utc, replace};

/// The data-partition copy, under the state directory.
pub const FILE: &str = "boots";
/// The boot-partition copy, when the state directory can't be written.
pub const BOOT_FILE: &str = "boot-history";
/// The entries kept when the board file gives no `boots_keep`.
pub const DEFAULT_KEEP: usize = 20;
/// `end` of a boot with no clean stop in its first [`SETTLED`] (and of each boot while it is there).
pub const END_SHORT: &str = "short";
/// `end` of a boot that has run [`SETTLED`] with no clean stop yet.
pub const END_UP: &str = "up";
/// `end` of a boot whose daemon stopped cleanly.
pub const END_STOPPED: &str = "stopped";
/// After `end` when the board saw its supply under voltage in that boot.
pub const UV: &str = "+uv";
/// How long a boot runs before its `end` says [`END_UP`].
pub const SETTLED: std::time::Duration = std::time::Duration::from_secs(120);
/// The most bytes of `end`: `stopped+uv`.
const END_LEN: usize = 10;
/// The outcome an entry has while its trial is still running.
pub const ON_TRIAL: &str = "on-trial";
/// The outcome of a boot the board made because its power was lost: by the supply, or by someone
/// taking the plug out.
pub const POWER_LOST: &str = "power-lost";
/// The most bytes `lemnos/boots` may take (its named-file bound; `named-files` serves it with this).
pub const FILE_BOUND: usize = 16 << 10;
/// The most bytes of any free-text field: a slot id, an outcome, a reset reason, a request, a boot
/// id, or a fall-back reason. A longer value is cut to this (see [`field`]).
pub const MAX_FIELD: usize = 96;
/// The width of a timestamp, `YYYY-MM-DDTHH:MM:SSZ`, as `now_utc` writes it.
pub const UTC_LEN: usize = 20;
/// The most digits of a boot number (a `u64`).
const NUMBER_LEN: usize = u64::MAX.ilog10() as usize + 1;
/// The width of the flag, `yes` or `no` (or `-`).
const FLAG_LEN: usize = 3;
/// The most bytes of one line: the number, the timestamp, the six free-text fields at their cut,
/// the flag, the end, nine separators and the newline.
pub const MAX_LINE: usize = NUMBER_LEN + UTC_LEN + 6 * MAX_FIELD + FLAG_LEN + END_LEN + 9 + 1;
/// The most boots the history keeps: every entry at its full size still fits [`FILE_BOUND`].
pub const MAX_KEEP: usize = FILE_BOUND / MAX_LINE;

/// `n` in decimal as ASCII, with its length, for the refusal text built at compile time.
const fn digits(n: usize) -> ([u8; NUMBER_LEN], usize) {
    let mut len = 0;
    let mut rest = n;
    loop {
        len += 1;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let mut out = [0u8; NUMBER_LEN];
    let mut rest = n;
    let mut i = len;
    loop {
        i -= 1;
        out[i] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if i == 0 {
            break;
        }
    }
    (out, len)
}

const KEEP_DIGITS: ([u8; NUMBER_LEN], usize) = digits(MAX_KEEP);
const BOUND_DIGITS: ([u8; NUMBER_LEN], usize) = digits(FILE_BOUND);
const LINE_DIGITS: ([u8; NUMBER_LEN], usize) = digits(MAX_LINE);
const REFUSAL_HEAD: &[u8] = b"must be at most ";
const REFUSAL_BOUND: &[u8] = b": lemnos/boots is ";
const REFUSAL_LINE: &[u8] = b" bytes and a boot is at most ";
const REFUSAL_END: &[u8] = b" bytes";
const REFUSAL_LEN: usize = REFUSAL_HEAD.len()
    + KEEP_DIGITS.1
    + REFUSAL_BOUND.len()
    + BOUND_DIGITS.1
    + REFUSAL_LINE.len()
    + LINE_DIGITS.1
    + REFUSAL_END.len();

const fn put(out: &mut [u8; REFUSAL_LEN], mut at: usize, src: &[u8]) -> usize {
    let mut i = 0;
    while i < src.len() {
        out[at] = src[i];
        at += 1;
        i += 1;
    }
    at
}

const fn put_digits(
    out: &mut [u8; REFUSAL_LEN],
    mut at: usize,
    number: ([u8; NUMBER_LEN], usize),
) -> usize {
    let mut i = 0;
    while i < number.1 {
        out[at] = number.0[i];
        at += 1;
        i += 1;
    }
    at
}

const REFUSAL_BYTES: [u8; REFUSAL_LEN] = {
    let mut out = [0u8; REFUSAL_LEN];
    let mut at = put(&mut out, 0, REFUSAL_HEAD);
    at = put_digits(&mut out, at, KEEP_DIGITS);
    at = put(&mut out, at, REFUSAL_BOUND);
    at = put_digits(&mut out, at, BOUND_DIGITS);
    at = put(&mut out, at, REFUSAL_LINE);
    at = put_digits(&mut out, at, LINE_DIGITS);
    let _ = put(&mut out, at, REFUSAL_END);
    out
};

/// Why a `boots_keep` above [`MAX_KEEP`] is refused: the limit, and the bound it comes from.
pub const KEEP_REFUSAL: &str = match core::str::from_utf8(&REFUSAL_BYTES) {
    Ok(text) => text,
    Err(_) => panic!("the refusal text is ASCII"),
};

/// One boot's entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Monotonic: the last entry's plus one.
    pub n: u64,
    /// When the boot was recorded (UTC).
    pub utc: String,
    pub slot: String,
    pub outcome: String,
    pub reset: String,
    pub requested: String,
    /// The kernel's boot id.
    pub boot: String,
    /// Why the trial fell back, as the file holds it (`-` when there is none).
    pub reason: String,
    /// Whether the board's clock was unknown when the boot began; `None` for a record that
    /// predates the flag.
    pub utc_unknown: Option<bool>,
    /// How the boot ended (see the module's documentation): `-` for a line from before the field.
    pub end: String,
}

impl Entry {
    /// `end` without its [`UV`].
    #[must_use]
    pub fn ended(&self) -> &str {
        self.end.strip_suffix(UV).unwrap_or(&self.end)
    }

    /// Whether the board saw its supply under voltage in this boot.
    #[must_use]
    pub fn under_voltage(&self) -> bool {
        self.end.ends_with(UV)
    }
}

/// A value as one field: whitespace becomes `_`, an empty value `-`.
pub fn field(value: &str) -> String {
    let text: String = clip(value.trim())
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect();
    if text.is_empty() { "-".into() } else { text }
}

/// The file form of an unknown clock flag.
fn flag_field(flag: Option<bool>) -> &'static str {
    match flag {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    }
}

impl Entry {
    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {} {} {} {} {}\n",
            self.n,
            field(&self.utc),
            field(&self.slot),
            field(&self.outcome),
            field(&self.reset),
            field(&self.requested),
            field(&self.boot),
            field(&self.reason),
            flag_field(self.utc_unknown),
            field(&self.end),
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let mut entry = Self {
            n: parts.next()?.parse().ok()?,
            utc: parts.next()?.to_string(),
            slot: parts.next()?.to_string(),
            outcome: parts.next()?.to_string(),
            reset: parts.next()?.to_string(),
            requested: parts.next()?.to_string(),
            boot: parts.next()?.to_string(),
            reason: "-".into(),
            utc_unknown: None,
            end: "-".into(),
        };
        if let Some(reason) = parts.next() {
            entry.reason = reason.to_string();
            entry.utc_unknown = match parts.next()? {
                "yes" => Some(true),
                "no" => Some(false),
                "-" => None,
                _ => return None,
            };
            if let Some(end) = parts.next() {
                entry.end = end.to_string();
            }
        }
        parts.next().is_none().then_some(entry)
    }
}

/// The entries in `text`, oldest first; a malformed line is skipped.
pub fn parse(text: &str) -> Vec<Entry> {
    text.lines().filter_map(Entry::parse).collect()
}

/// The entries as the file holds them.
pub fn render(entries: &[Entry]) -> String {
    entries.iter().map(Entry::line).collect()
}

/// A field's value for JSON: the file's `-` is an empty string, as the other JSON of the driver has
/// no value as "".
fn json_text(value: &str) -> &str {
    if value == "-" { "" } else { value }
}

/// The entries as a JSON array, oldest first. Strings are as the file holds them (a reason's
/// whitespace is `_`); a missing value is `""`, and `utc_unknown` is `true`, `false`, or `null` for
/// a record from before the flag.
pub fn render_json(entries: &[Entry]) -> String {
    let mut out = String::from("[");
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"n\":{},\"utc\":", entry.n));
        quoted(json_text(&entry.utc), &mut out);
        for (key, value) in [
            ("slot", &entry.slot),
            ("outcome", &entry.outcome),
            ("reset", &entry.reset),
            ("requested", &entry.requested),
            ("boot", &entry.boot),
            ("reason", &entry.reason),
            ("end", &entry.end),
        ] {
            out.push_str(&format!(",\"{key}\":"));
            quoted(json_text(value), &mut out);
        }
        out.push_str(",\"utc_unknown\":");
        out.push_str(match entry.utc_unknown {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        });
        out.push('}');
    }
    out.push(']');
    out
}

/// The JSON array of a boot history as the boot-history reply holds it (see [`render`]).
pub fn render_json_text(text: &str) -> String {
    render_json(&parse(text))
}

fn data_path(layout: &Layout) -> PathBuf {
    layout.marker(FILE)
}

fn last_n(entries: &[Entry]) -> u64 {
    entries.last().map_or(0, |entry| entry.n)
}

/// The history, from the data partition only. Empty when it can't be read. (A boot-partition copy
/// of an earlier design is never read: nothing writes or reads one at run time.)
pub fn load(layout: &Layout) -> Vec<Entry> {
    fs::read_to_string(data_path(layout))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Writes `entries` to the data partition's copy. The boot partition is not written at run time
/// (a rewrite of a FAT file there is not cut-safe, and nothing else on it changes at run time): when
/// the data partition refuses, the error is returned and the history keeps its previous state.
pub fn save(layout: &Layout, entries: &[Entry]) -> io::Result<()> {
    let text = render(entries);
    fs::create_dir_all(layout.state_dir())
        .and_then(|()| replace(&data_path(layout), text.as_bytes()))
}

/// Records boot `boot` (the kernel's id) with its slot, outcome, reset reason, request and whether
/// its clock was unknown, keeping the newest `keep` entries. The caller says the outcome:
/// `ON_TRIAL` for a running trial, [`POWER_LOST`] after a power loss, else `unknown`. Returns `false` and writes nothing when this boot
/// already has an entry.
#[allow(clippy::too_many_arguments)]
pub fn append(
    layout: &Layout,
    boot: &str,
    slot: &str,
    outcome: &str,
    reset: &str,
    requested: &str,
    utc_unknown: bool,
    keep: usize,
) -> io::Result<bool> {
    let mut entries = load(layout);
    if entries
        .last()
        .is_some_and(|entry| entry.boot == field(boot))
    {
        return Ok(false);
    }
    entries.push(Entry {
        n: last_n(&entries) + 1,
        utc: now_utc(),
        slot: slot.to_string(),
        outcome: field(outcome),
        reset: reset.to_string(),
        requested: requested.to_string(),
        boot: field(boot),
        reason: "-".into(),
        utc_unknown: Some(utc_unknown),
        end: END_SHORT.into(),
    });
    let keep = keep.max(1);
    if entries.len() > keep {
        let drop = entries.len() - keep;
        entries.drain(..drop);
    }
    save(layout, &entries)?;
    Ok(true)
}

/// Sets the outcome and reason of the newest entry for `boot` (this boot's entry), so the history
/// says what the boot found. A boot with no entry is left alone. Returns whether an entry changed.
pub fn annotate(layout: &Layout, boot: &str, outcome: &str, reason: &str) -> io::Result<bool> {
    let mut entries = load(layout);
    let Some(entry) = entries
        .iter_mut()
        .rev()
        .find(|entry| entry.boot == field(boot))
    else {
        return Ok(false);
    };
    entry.outcome = field(outcome);
    entry.reason = field(reason);
    save(layout, &entries)?;
    Ok(true)
}

/// Sets how boot `boot` ended, to `end` (one of the `END_*` words), keeping its [`UV`]; with `uv`,
/// adds [`UV`]. Writes nothing when the entry already says so. Returns whether it changed.
pub fn set_end(layout: &Layout, boot: &str, end: &str, uv: bool) -> io::Result<bool> {
    let mut entries = load(layout);
    let Some(entry) = entries
        .iter_mut()
        .rev()
        .find(|entry| entry.boot == field(boot))
    else {
        return Ok(false);
    };
    let uv = uv || entry.under_voltage();
    let next = format!("{end}{}", if uv { UV } else { "" });
    if entry.end == next {
        return Ok(false);
    }
    entry.end = next;
    save(layout, &entries)?;
    Ok(true)
}

/// How many starts in a row, this one (`boot`) included, came after a boot that ended
/// [`END_SHORT`]: the boots before `boot`, newest first, counted until one ended otherwise. A line
/// from before `end` ends the count. Zero when the boot before ended well.
#[must_use]
pub fn unclean_starts(entries: &[Entry], boot: &str) -> u32 {
    let boot = field(boot);
    let mut count = 0;
    for entry in entries.iter().rev().filter(|entry| entry.boot != boot) {
        if entry.ended() != END_SHORT {
            break;
        }
        count += 1;
    }
    count
}

/// Sets the outcome and reason of the newest entry for `slot` that is still on trial, so a fall
/// back says why (`reason` is a [`field`], cut to [`MAX_FIELD`] bytes; a confirm passes `""`). A slot with no
/// such entry is left alone.
pub fn set_outcome(layout: &Layout, slot: &str, outcome: &str, reason: &str) -> io::Result<()> {
    let mut entries = load(layout);
    let Some(entry) = entries
        .iter_mut()
        .rev()
        .find(|entry| entry.slot == slot && entry.outcome == ON_TRIAL)
    else {
        return Ok(());
    };
    entry.outcome = field(outcome);
    entry.reason = field(reason);
    save(layout, &entries)
}

/// The longest prefix of `text` that is at most [`MAX_FIELD`] bytes, cut on a character.
fn clip(text: &str) -> &str {
    let mut end = text.len().min(MAX_FIELD);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    fn layout(dir: &TempDir) -> Layout {
        Layout::new(dir.0.join("data"), dir.0.join("boot"))
    }

    #[test]
    fn an_entry_round_trips_and_a_bad_line_is_skipped() {
        let entry = Entry {
            n: 3,
            utc: "2026-11-13T10:00:00Z".into(),
            slot: "a".into(),
            outcome: ON_TRIAL.into(),
            reset: "wdt 32".into(),
            requested: "by:7".into(),
            boot: "b1".into(),
            reason: "-".into(),
            utc_unknown: None,
            end: "-".into(),
        };
        let text = format!("garbage\n{}", render(std::slice::from_ref(&entry)));
        assert_eq!(
            parse(&text),
            vec![Entry {
                reset: "wdt_32".into(),
                ..entry.clone()
            }]
        );
        assert!(
            parse("1 x a b c d").is_empty(),
            "six fields is not an entry"
        );
    }

    #[test]
    fn one_boot_writes_one_entry_and_the_history_is_bounded() {
        let dir = TempDir::new("boots-bounded");
        let layout = layout(&dir);
        assert!(append(&layout, "boot-1", "a", "unknown", "none", "-", false, 2).unwrap());
        assert!(
            !append(&layout, "boot-1", "a", "unknown", "none", "-", false, 2).unwrap(),
            "same boot: no entry"
        );
        assert!(append(&layout, "boot-2", "b", "unknown", "none", "-", false, 2).unwrap());
        assert!(append(&layout, "boot-3", "c", "unknown", "none", "-", false, 2).unwrap());
        let kept = load(&layout);
        assert_eq!(kept.len(), 2, "only the newest two are kept");
        assert_eq!(kept.iter().map(|e| e.n).collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn an_unwritable_state_directory_refuses_the_history_and_writes_no_boot_file() {
        let dir = TempDir::new("boots-fallback");
        let layout = layout(&dir);
        fs::create_dir_all(&layout.boot).unwrap();
        // A file where the state directory must be: nothing can be written there.
        fs::create_dir_all(&layout.data).unwrap();
        fs::create_dir_all(layout.data.join("board")).unwrap();
        fs::write(layout.data.join("board/slots"), b"blocked").unwrap();
        assert!(append(&layout, "boot-1", "a", "unknown", "none", "-", false, 4).is_err());
        assert!(
            !layout.boot.join(BOOT_FILE).exists(),
            "no run-time write to the boot partition"
        );
        assert!(load(&layout).is_empty());
    }

    #[test]
    fn a_trial_entry_is_rewritten_once_when_it_resolves() {
        let dir = TempDir::new("boots-outcome");
        let layout = layout(&dir);
        append(&layout, "boot-1", "a", "unknown", "none", "-", false, 16).unwrap();
        append(&layout, "boot-2", "t", ON_TRIAL, "none", "-", false, 16).unwrap();
        set_outcome(&layout, "t", "confirmed", "").unwrap();
        set_outcome(&layout, "t", "fell-back", "").unwrap();
        let entries = load(&layout);
        assert_eq!(
            entries[1].outcome, "confirmed",
            "a resolved entry is not rewritten again"
        );
        assert_eq!(entries[0].outcome, "unknown");
    }

    #[test]
    fn the_reason_and_the_clock_flag_round_trip() {
        let entry = Entry {
            n: 4,
            utc: "2026-09-04T00:00:01Z".into(),
            slot: "b".into(),
            outcome: "fell-back".into(),
            reset: "none".into(),
            requested: "-".into(),
            boot: "b4".into(),
            reason: "power_lost_before_daemon".into(),
            utc_unknown: Some(true),
            end: "stopped+uv".into(),
        };
        assert_eq!(parse(&render(std::slice::from_ref(&entry))), vec![entry]);
    }

    #[test]
    fn a_record_from_before_the_reason_and_the_flag_still_parses() {
        let entries = parse("3 2026-11-13T10:00:00Z a on-trial wdt_32 by:7 b1\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].reason, "-");
        assert_eq!(entries[0].utc_unknown, None, "the flag was not recorded");
        assert_eq!(
            render(&entries),
            "3 2026-11-13T10:00:00Z a on-trial wdt_32 by:7 b1 - - -\n"
        );
    }

    #[test]
    fn a_reason_is_kept_for_a_fall_back_and_cleared_by_a_confirm() {
        let dir = TempDir::new("boots-reason");
        let layout = layout(&dir);
        append(&layout, "boot-1", "t", ON_TRIAL, "none", "-", false, 16).unwrap();
        set_outcome(
            &layout,
            "t",
            "fell-back",
            "slot t did not reach a running daemon",
        )
        .unwrap();
        let entries = load(&layout);
        assert_eq!(entries[0].outcome, "fell-back");
        assert_eq!(entries[0].reason, "slot_t_did_not_reach_a_running_daemon");
        append(&layout, "boot-2", "u", ON_TRIAL, "none", "-", false, 16).unwrap();
        set_outcome(&layout, "u", "confirmed", "").unwrap();
        assert_eq!(load(&layout)[1].reason, "-");
    }

    #[test]
    fn a_long_reason_is_cut_so_the_history_stays_bounded() {
        let dir = TempDir::new("boots-long-reason");
        let layout = layout(&dir);
        append(&layout, "boot-1", "t", ON_TRIAL, "none", "-", false, 16).unwrap();
        set_outcome(&layout, "t", "fell-back", &"x".repeat(500)).unwrap();
        let reason = &load(&layout)[0].reason;
        assert_eq!(reason.len(), MAX_FIELD);
    }

    #[test]
    fn each_boot_writes_whether_its_clock_was_unknown() {
        let dir = TempDir::new("boots-clock-flag");
        let layout = layout(&dir);
        append(&layout, "boot-1", "a", "unknown", "none", "-", true, 16).unwrap();
        append(&layout, "boot-2", "a", "unknown", "none", "-", false, 16).unwrap();
        let entries = load(&layout);
        assert_eq!(entries[0].utc_unknown, Some(true));
        assert_eq!(entries[1].utc_unknown, Some(false));
    }

    #[test]
    fn the_json_form_lists_the_entries_oldest_first_and_nulls_an_unrecorded_flag() {
        let text = "1 2026-09-04T00:00:00Z - unknown none - b1\n\
                    2 2026-09-04T00:00:09Z a fell-back wdt_32 by:7 b2 power_lost_before_daemon yes\n";
        assert_eq!(
            render_json_text(text),
            "[{\"n\":1,\"utc\":\"2026-09-04T00:00:00Z\",\"slot\":\"\",\"outcome\":\"unknown\",\"reset\":\"none\",\"requested\":\"\",\"boot\":\"b1\",\"reason\":\"\",\"end\":\"\",\"utc_unknown\":null},{\"n\":2,\"utc\":\"2026-09-04T00:00:09Z\",\"slot\":\"a\",\"outcome\":\"fell-back\",\"reset\":\"wdt_32\",\"requested\":\"by:7\",\"boot\":\"b2\",\"reason\":\"power_lost_before_daemon\",\"end\":\"\",\"utc_unknown\":true}]"
        );
        assert_eq!(render_json_text(""), "[]");
    }

    /// One entry with every free-text field at its cut, the longest number, and the flag.
    fn full_entry(n: u64) -> Entry {
        let full = "x".repeat(MAX_FIELD);
        Entry {
            n,
            utc: "9999-12-31T23:59:59Z".into(),
            slot: full.clone(),
            outcome: full.clone(),
            reset: full.clone(),
            requested: full.clone(),
            boot: full.clone(),
            reason: full,
            utc_unknown: Some(true),
            end: format!("{END_STOPPED}{UV}"),
        }
    }

    #[test]
    fn the_largest_keep_at_full_entry_size_fits_the_file_bound() {
        let entries: Vec<Entry> = (0..MAX_KEEP as u64)
            .map(|i| full_entry(u64::MAX - i))
            .collect();
        let text = render(&entries);
        assert_eq!(text.len(), MAX_KEEP * MAX_LINE, "every line at its worst");
        assert!(text.len() <= FILE_BOUND, "{} over {FILE_BOUND}", text.len());
    }

    #[test]
    fn one_more_than_the_largest_keep_at_full_entry_size_does_not_fit() {
        let entries: Vec<Entry> = (0..=MAX_KEEP as u64)
            .map(|i| full_entry(u64::MAX - i))
            .collect();
        assert!(render(&entries).len() > FILE_BOUND);
    }

    #[test]
    fn the_refusal_names_the_limit_and_the_bound() {
        assert_eq!(
            KEEP_REFUSAL,
            format!(
                "must be at most {MAX_KEEP}: lemnos/boots is {FILE_BOUND} bytes and a boot is at most {MAX_LINE} bytes"
            )
        );
    }

    #[test]
    fn a_history_of_the_largest_keep_at_full_size_is_written_inside_the_bound() {
        let dir = TempDir::new("boots-full-size");
        let layout = layout(&dir);
        let full = "x".repeat(MAX_FIELD);
        for i in 0..MAX_KEEP as u64 + 3 {
            let boot = format!("boot-{i}-{full}");
            append(
                &layout, &boot, &full, ON_TRIAL, &full, &full, true, MAX_KEEP,
            )
            .unwrap();
            set_outcome(&layout, &full, "fell-back", &full).unwrap();
        }
        assert_eq!(load(&layout).len(), MAX_KEEP);
        let on_disk = fs::metadata(data_path(&layout)).unwrap().len();
        assert!(on_disk <= FILE_BOUND as u64, "{on_disk} over {FILE_BOUND}");
    }

    #[test]
    fn a_clock_utc_is_the_width_the_line_is_sized_for() {
        assert_eq!(crate::store::now_utc().len(), UTC_LEN);
    }

    #[test]
    fn a_line_from_before_the_end_reads_with_end_not_known() {
        let nine = "5 2026-12-11T09:13:25Z a power-lost rsts=0x1000 - b5 - no\n";
        let entry = &parse(nine)[0];
        assert_eq!(entry.end, "-");
        assert!(!entry.under_voltage());
        assert_eq!(
            unclean_starts(&parse(nine), "b6"),
            0,
            "an unknown end counts nothing"
        );
    }

    #[test]
    fn a_boot_starts_short_then_says_how_it_ended_and_keeps_under_voltage() {
        let dir = TempDir::new("boots-end");
        let layout = layout(&dir);
        append(&layout, "b1", "a", "unknown", "-", "-", false, DEFAULT_KEEP).unwrap();
        assert_eq!(load(&layout)[0].end, END_SHORT);
        assert!(set_end(&layout, "b1", END_SHORT, true).unwrap());
        assert_eq!(load(&layout)[0].end, "short+uv");
        assert!(set_end(&layout, "b1", END_UP, false).unwrap());
        assert_eq!(
            load(&layout)[0].end,
            "up+uv",
            "under voltage once seen stays"
        );
        assert!(
            !set_end(&layout, "b1", END_UP, false).unwrap(),
            "no change, no write"
        );
        assert!(set_end(&layout, "b1", END_STOPPED, false).unwrap());
        let entry = &load(&layout)[0];
        assert_eq!((entry.ended(), entry.under_voltage()), (END_STOPPED, true));
    }

    #[test]
    fn unclean_starts_count_back_until_a_boot_ended_well() {
        let dir = TempDir::new("boots-unclean");
        let layout = layout(&dir);
        let ends = [
            END_SHORT,
            END_STOPPED,
            END_SHORT,
            END_SHORT,
            END_UP,
            END_SHORT,
            END_SHORT,
        ];
        for (i, end) in ends.iter().enumerate() {
            let boot = format!("b{i}");
            append(
                &layout,
                &boot,
                "a",
                "unknown",
                "-",
                "-",
                false,
                DEFAULT_KEEP,
            )
            .unwrap();
            set_end(&layout, &boot, end, false).unwrap();
        }
        append(&layout, "b7", "a", "unknown", "-", "-", false, DEFAULT_KEEP).unwrap();
        let entries = load(&layout);
        assert_eq!(
            unclean_starts(&entries, "b7"),
            2,
            "b6 and b5; b4 ran past two minutes"
        );
        assert_eq!(
            unclean_starts(&entries[..4], "b4"),
            2,
            "b3 and b2; b1 stopped cleanly"
        );
        assert_eq!(unclean_starts(&entries[..2], "b2"), 0);
        assert_eq!(
            unclean_starts(&entries[..1], "b1"),
            1,
            "the first boot ended short"
        );
    }
}
