//! The boot history: one line per boot, kept with the slot records (`lemnos/boots`).
//!
//! On the data partition it is `board/slots/boots`; when the state directory can't be written it
//! is also kept on the boot partition as `boot-history`, beside `trial-reason`, which the loader
//! never reads. The reader takes whichever copy holds the later boot. A boot writes one entry
//! (the kernel's boot id is in it, so a driver restarted within a boot writes none more), and a
//! trial's entry is rewritten once when the trial resolves.
//!
//! An entry is one line of nine space-separated fields, a value's whitespace replaced by `_`:
//! `<n> <utc> <slot> <outcome> <reset> <requested> <boot> <reason> <utc-unknown>`. `outcome` is
//! `on-trial`, `confirmed`, `fell-back` or `unknown`; `reset` is the raw reset reason (`none` when
//! unreadable); `requested` is `by:<caller>` when the previous run asked for the restart through
//! `system.reboot`, else `-`. `reason` is why a trial fell back (the resolution's reason, cut to
//! [`MAX_REASON`] bytes), else `-`. `utc-unknown` is `yes` when the board's clock was not known to
//! be set when the boot began (no RTC had set it and time sync had not), `no` when it was.
//! A line of the first seven fields, from before `reason` and `utc-unknown`, still reads: its
//! reason is `-` and its flag is not recorded ([`Entry::utc_unknown`] is `None`).
//! [`render_json`] is the same entries as a JSON array. Nothing secret is stored.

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
pub const DEFAULT_KEEP: usize = 16;
/// The outcome an entry has while its trial is still running.
pub const ON_TRIAL: &str = "on-trial";
/// The most bytes of a fall-back reason an entry keeps: the history stays inside its file bound.
pub const MAX_REASON: usize = 96;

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
}

/// A value as one field: whitespace becomes `_`, an empty value `-`.
pub fn field(value: &str) -> String {
    let text: String = value
        .trim()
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
            "{} {} {} {} {} {} {} {} {}\n",
            self.n,
            field(&self.utc),
            field(&self.slot),
            field(&self.outcome),
            field(&self.reset),
            field(&self.requested),
            field(&self.boot),
            field(&self.reason),
            flag_field(self.utc_unknown)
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
        };
        if let Some(reason) = parts.next() {
            entry.reason = reason.to_string();
            entry.utc_unknown = match parts.next()? {
                "yes" => Some(true),
                "no" => Some(false),
                "-" => None,
                _ => return None,
            };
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
/// `ON_TRIAL` for a running trial, else `unknown`. Returns `false` and writes nothing when this boot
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
    });
    let keep = keep.max(1);
    if entries.len() > keep {
        let drop = entries.len() - keep;
        entries.drain(..drop);
    }
    save(layout, &entries)?;
    Ok(true)
}

/// Sets the outcome of the newest entry for `boot` (this boot's entry), so the history says what the
/// boot found. A boot with no entry is left alone. Returns whether an entry changed.
pub fn annotate(layout: &Layout, boot: &str, outcome: &str) -> io::Result<bool> {
    let mut entries = load(layout);
    let Some(entry) = entries
        .iter_mut()
        .rev()
        .find(|entry| entry.boot == field(boot))
    else {
        return Ok(false);
    };
    entry.outcome = field(outcome);
    save(layout, &entries)?;
    Ok(true)
}

/// Sets the outcome and reason of the newest entry for `slot` that is still on trial, so a fall
/// back says why (`reason` is cut to [`MAX_REASON`] bytes; a confirm passes `""`). A slot with no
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
    entry.reason = field(clip(reason));
    save(layout, &entries)
}

/// The longest prefix of `text` that is at most [`MAX_REASON`] bytes, cut on a character.
fn clip(text: &str) -> &str {
    let mut end = text.len().min(MAX_REASON);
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
            "3 2026-11-13T10:00:00Z a on-trial wdt_32 by:7 b1 - -\n"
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
        assert_eq!(reason.len(), MAX_REASON);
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
            "[{\"n\":1,\"utc\":\"2026-09-04T00:00:00Z\",\"slot\":\"\",\"outcome\":\"unknown\",\"reset\":\"none\",\"requested\":\"\",\"boot\":\"b1\",\"reason\":\"\",\"utc_unknown\":null},{\"n\":2,\"utc\":\"2026-09-04T00:00:09Z\",\"slot\":\"a\",\"outcome\":\"fell-back\",\"reset\":\"wdt_32\",\"requested\":\"by:7\",\"boot\":\"b2\",\"reason\":\"power_lost_before_daemon\",\"utc_unknown\":true}]"
        );
        assert_eq!(render_json_text(""), "[]");
    }
}
