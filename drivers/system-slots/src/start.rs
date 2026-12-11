//! The start hold (`system.start/1`): a board that restarted several times in a row without
//! shutting down, each time within two minutes of its start, comes up with its heavy work held.
//!
//! The count comes from the boot history's `end` field (`lemnos_slot_store::boots`): each boot
//! says `short` from its start, `up` once it has run two minutes, `stopped` when the daemon
//! stopped cleanly. The starts in a row that followed a `short` boot are this start's unclean
//! count; at `hold_after_unclean` (3 by default, 0 for never) the start is held. A release lets the
//! held work start in this boot only, and is kept across a daemon restart in the same boot.
//!
//! Two boards powered up together should not start their heavy work at the same instant: each
//! takes `spread_ms`, from 0 to 4 s in 250 ms steps, from its own serial.
//!
//! The board's under-voltage alarm, when the board file names one (`power_alarm`), is read each
//! second; once it is set, this boot's `end` carries `+uv`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Unclean starts in a row that hold the start, when the board file says nothing.
pub const DEFAULT_HOLD_AFTER: u32 = 3;
/// Where the state is written for units to read, when the board file says nothing.
pub const DEFAULT_FILE: &str = "/run/lemnos/start";
/// Where `power_alarm = "hwmon:<name>/<file>"` is looked for.
pub const HWMON: &str = "/sys/class/hwmon";
/// The release, in the state directory: `<boot> <who>`, for this boot only.
pub const RELEASED_FILE: &str = "start-released";
/// The step and the number of steps of the spread: 0 to 4000 ms.
const SPREAD_STEP_MS: u32 = 250;
const SPREAD_STEPS: u64 = 17;
/// How often the under-voltage alarm is read.
pub const ALARM_EVERY_NS: u64 = 1_000_000_000;

/// The health while held.
pub const HELD: &str = "held: restarted 3 or more times in a row without shutting down, each within 2 minutes: power? (system.start release starts the held work)";

/// The start's state in this boot.
#[derive(Debug, Clone)]
pub struct Hold {
    /// Unclean starts in a row that hold the start; 0 never holds.
    pub after: u32,
    /// This start's unclean starts in a row.
    pub unclean: u32,
    /// Who released the hold in this boot.
    pub released_by: Option<String>,
    pub spread_ms: u32,
    /// Where the state is written for units to read; `None` writes nowhere.
    pub file: Option<PathBuf>,
    /// The board file's `power_alarm`, and the file it was found at.
    pub alarm_spec: Option<String>,
    pub alarm: Option<PathBuf>,
    /// Where `hwmon:` names are looked for.
    pub hwmon: PathBuf,
    /// Whether this boot's `end` already says it saw under voltage, and says `up`.
    pub uv_seen: bool,
    pub up_marked: bool,
    pub next_alarm_ns: u64,
}

impl Default for Hold {
    fn default() -> Self {
        Self {
            after: DEFAULT_HOLD_AFTER,
            unclean: 0,
            released_by: None,
            spread_ms: 0,
            file: None,
            alarm_spec: None,
            alarm: None,
            hwmon: PathBuf::from(HWMON),
            uv_seen: false,
            up_marked: false,
            next_alarm_ns: 0,
        }
    }
}

impl Hold {
    /// Whether the heavy work is held now.
    #[must_use]
    pub fn held(&self) -> bool {
        self.after > 0 && self.unclean >= self.after && self.released_by.is_none()
    }

    /// The text `state` returns and the file holds.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = format!(
            "{}\nunclean {}\nspread_ms {}\n",
            if self.held() { "held" } else { "go" },
            self.unclean,
            self.spread_ms
        );
        if self.held() {
            out.push_str(&format!(
                "reason restarted {} times in a row without shutting down, each within 2 minutes: power?\n",
                self.unclean
            ));
        }
        if let Some(by) = &self.released_by {
            out.push_str(&format!("released by {by}\n"));
        }
        out
    }

    /// Writes the text to the file, when there is one. A failed write leaves the method's answer.
    pub fn publish(&self) {
        if let Some(file) = &self.file {
            if let Some(dir) = file.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = lemnos_slot_store::store::replace(file, self.text().as_bytes());
        }
    }

    /// Whether the under-voltage alarm is set now. The file is found once (an `hwmon:` name may
    /// come late in the boot); a file that can't be read is not an alarm.
    pub fn alarm_set(&mut self) -> bool {
        if self.alarm.is_none() {
            self.alarm = self
                .alarm_spec
                .as_deref()
                .and_then(|spec| alarm_path(spec, &self.hwmon));
        }
        self.alarm.as_deref().is_some_and(read_alarm)
    }
}

/// The spread for a board, from its serial: the same board always waits the same.
#[must_use]
pub fn spread_ms(serial: &str) -> u32 {
    // FNV-1a: small and stable, and two serials a digit apart land apart.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in serial.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    // At most 16, so the cast keeps it.
    (hash % SPREAD_STEPS) as u32 * SPREAD_STEP_MS
}

/// The file `spec` names: a path, or `hwmon:<name>/<file>`, the hwmon device whose `name` is
/// `<name>`. `None` while no such device is there.
#[must_use]
pub fn alarm_path(spec: &str, hwmon: &Path) -> Option<PathBuf> {
    let Some(rest) = spec.strip_prefix("hwmon:") else {
        return Some(PathBuf::from(spec));
    };
    let (name, attr) = rest.split_once('/')?;
    fs::read_dir(hwmon)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|dir| fs::read_to_string(dir.join("name")).is_ok_and(|text| text.trim() == name))
        .map(|dir| dir.join(attr))
}

/// Whether an alarm file reads set: anything but `0`. Reads into a buffer on the stack.
fn read_alarm(path: &Path) -> bool {
    let mut buf = [0u8; 16];
    let Ok(len) = File::open(path).and_then(|mut file| file.read(&mut buf)) else {
        return false;
    };
    let text = buf[..len].trim_ascii();
    !text.is_empty() && text != b"0"
}

/// Who released this boot's hold, from the state directory's record.
#[must_use]
pub fn released(state_dir: &Path, boot: &str) -> Option<String> {
    let text = fs::read_to_string(state_dir.join(RELEASED_FILE)).ok()?;
    let (on, by) = text.trim().split_once(' ')?;
    (on == boot).then(|| by.to_string())
}

/// Records the release for this boot.
pub fn release(state_dir: &Path, boot: &str, by: &str) -> std::io::Result<()> {
    fs::create_dir_all(state_dir)?;
    lemnos_slot_store::store::replace(
        &state_dir.join(RELEASED_FILE),
        format!("{boot} {by}\n").as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spread_is_from_the_serial_and_within_four_seconds() {
        let a = spread_ms("a317bcbee5226d57");
        assert_eq!(
            a,
            spread_ms("a317bcbee5226d57"),
            "the same board waits the same"
        );
        assert_eq!(a % SPREAD_STEP_MS, 0);
        let all: std::collections::BTreeSet<u32> = (0..200)
            .map(|n| spread_ms(&format!("serial-{n}")))
            .collect();
        assert!(all.iter().all(|ms| *ms <= 4000), "{all:?}");
        assert_eq!(
            all.len(),
            SPREAD_STEPS as usize,
            "every step is used: {all:?}"
        );
    }

    #[test]
    fn the_text_says_held_and_why_then_go_and_who_released_it() {
        let mut hold = Hold {
            unclean: 3,
            spread_ms: 750,
            ..Hold::default()
        };
        assert_eq!(
            hold.text(),
            "held\nunclean 3\nspread_ms 750\nreason restarted 3 times in a row without shutting down, each within 2 minutes: power?\n"
        );
        hold.released_by = Some("caller 7".into());
        assert_eq!(
            hold.text(),
            "go\nunclean 3\nspread_ms 750\nreleased by caller 7\n"
        );
        hold.after = 0;
        hold.released_by = None;
        assert!(!hold.held(), "0 never holds");
    }
}
