//! The record of a stall's controller registers on Linux ([`UsbFunction::controller_look`],
//! [`UsbFunction::controller_record`]).
//!
//! Each look reads the registers the SoC map lists for the controller ([`LookSpec`]) through the
//! kernel module's look request (`LEMNOS_IOC_LOOK`, kernel/lemnos.h), into a ring of the last
//! [`LOOKS`]. The module reads only: it maps the controller's memory for the call, and refuses a
//! controller that is runtime-suspended or whose guard register says its clock is gated. A refusal
//! is kept in the ring as the look's outcome. The ring and each slot's words are made once, when the
//! gadget is opened, so a look allocates nothing.
//!
//! At a stall the record goes to the daemon's log, one line per look, oldest first: when it was
//! taken (seconds on `CLOCK_MONOTONIC`) and each register as `NAME=0x…`, or why it was refused. Then
//! the registers the map marks `twice` are read twice, a millisecond apart, so a frame number shows
//! whether the controller still sees the host's start-of-frame packets.
//!
//! Untested on board: the module's request is tested in QEMU on devices of the test block module,
//! and this ring with a stand-in reader; the board check is step 7 of
//! `testing/board-runs/USB-IN-STALL.md`.
//!
//! [`UsbFunction::controller_look`]: lemnos_hal::UsbFunction::controller_look
//! [`UsbFunction::controller_record`]: lemnos_hal::UsbFunction::controller_record

use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use lemnos_linux_sys::module::{LOOK_MAX, LookGuard};

/// How many looks the ring keeps: with the stall watch's checks 5 s apart, the controller over the
/// last 15 to 20 seconds, which covers the three checks that make a stall.
pub const LOOKS: usize = 4;
/// The time between the two reads of the registers read twice.
const TWICE_GAP: Duration = Duration::from_millis(1);

/// What to read of one controller, from its SoC map entry: see docs/device-tree.md.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookSpec {
    /// The memory resource of the controller's platform device, counted from 0.
    pub resource: u32,
    /// The registers, by name and offset into the resource, in the order the record lists them.
    /// At most [`LOOK_MAX`].
    pub registers: Vec<(String, u32)>,
    /// The registers read twice at a stall, as indices into `registers`.
    pub twice: Vec<usize>,
    /// The register read first, and the bits of it that refuse the look when set.
    pub guard: Option<LookGuard>,
}

/// One look's read: offsets in, values out. The module behind it on a board; a test's own in tests.
pub(crate) trait Looker: Send {
    /// Reads the registers at the offsets in `regs` into it, or fails and leaves it as it was.
    fn look(&mut self, regs: &mut [u32]) -> io::Result<()>;
}

/// The module's look request for one platform device.
pub(crate) struct ModuleLooker {
    pub(crate) node: crate::module::Node,
    pub(crate) device: String,
    pub(crate) resource: u32,
    pub(crate) guard: Option<LookGuard>,
}

impl Looker for ModuleLooker {
    fn look(&mut self, regs: &mut [u32]) -> io::Result<()> {
        self.node
            .look(&self.device, self.resource, self.guard, regs)
    }
}

/// What a look came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The slot was never filled.
    Empty,
    Read,
    /// Refused or failed, with the error number.
    Refused(i32),
}

/// One look in the ring.
struct Slot {
    /// When it was taken, `CLOCK_MONOTONIC` ns.
    at_ns: u64,
    outcome: Outcome,
    values: [u32; LOOK_MAX],
}

/// The ring of looks of one controller.
pub(crate) struct Looks {
    looker: Box<dyn Looker>,
    spec: LookSpec,
    ring: Box<[Slot; LOOKS]>,
    /// Looks taken since the gadget was opened; the next goes into slot `taken % LOOKS`.
    taken: u64,
    /// The clock, `CLOCK_MONOTONIC` on a board.
    clock: fn() -> u64,
}

fn monotonic() -> u64 {
    lemnos_linux_sys::time::monotonic_ns().unwrap_or(0)
}

impl Looks {
    /// The ring for `spec`, read through `looker`. `None` for a spec with no registers or more than
    /// the module reads in one request: the map's check refuses both, so neither reaches here.
    pub(crate) fn new(looker: Box<dyn Looker>, spec: LookSpec) -> Option<Self> {
        Self::with_clock(looker, spec, monotonic)
    }

    fn with_clock(looker: Box<dyn Looker>, spec: LookSpec, clock: fn() -> u64) -> Option<Self> {
        let count = spec.registers.len();
        if count == 0 || count > LOOK_MAX || spec.twice.iter().any(|&i| i >= count) {
            return None;
        }
        let slot = || Slot {
            at_ns: 0,
            outcome: Outcome::Empty,
            values: [0; LOOK_MAX],
        };
        Some(Self {
            looker,
            spec,
            ring: Box::new([slot(), slot(), slot(), slot()]),
            taken: 0,
            clock,
        })
    }

    /// Takes one look into the ring, over its oldest. Allocates nothing.
    pub(crate) fn look(&mut self) {
        let count = self.spec.registers.len();
        let at = (self.taken % LOOKS as u64) as usize;
        self.taken = self.taken.wrapping_add(1);
        let slot = &mut self.ring[at];
        slot.at_ns = (self.clock)();
        let regs = &mut slot.values[..count];
        for (word, (_, offset)) in regs.iter_mut().zip(&self.spec.registers) {
            *word = *offset;
        }
        slot.outcome = match self.looker.look(regs) {
            Ok(()) => Outcome::Read,
            Err(error) => Outcome::Refused(error.raw_os_error().unwrap_or(0)),
        };
    }

    /// The record, a line at a time to `line`: the looks in the ring, oldest first, then the
    /// registers read twice, read now. Allocates: it is written at a stall only.
    pub(crate) fn record(&mut self, line: &mut dyn FnMut(&str)) {
        let first = self.taken.saturating_sub(LOOKS as u64);
        for n in first..self.taken {
            let slot = &self.ring[(n % LOOKS as u64) as usize];
            let mut text = format!(
                "controller record: look {} of {}, at {}: ",
                n - first + 1,
                self.taken - first,
                seconds(slot.at_ns)
            );
            match slot.outcome {
                Outcome::Empty => text.push_str("not taken"),
                Outcome::Read => {
                    let values = &slot.values[..self.spec.registers.len()];
                    for (i, ((name, _), value)) in
                        self.spec.registers.iter().zip(values).enumerate()
                    {
                        let gap = if i == 0 { "" } else { " " };
                        let _ = write!(text, "{gap}{name}={value:#010x}");
                    }
                }
                Outcome::Refused(errno) => text.push_str(refusal(errno)),
            }
            line(&text);
        }
        if self.taken == 0 {
            line("controller record: no look was taken");
        }
        if self.spec.twice.is_empty() {
            return;
        }
        let first = self.twice_read();
        std::thread::sleep(TWICE_GAP);
        let second = self.twice_read();
        let mut text = String::from("controller record: read twice, 1 ms apart, at the stall: ");
        match (first, second) {
            (Ok(first), Ok(second)) => {
                for (k, &i) in self.spec.twice.iter().enumerate() {
                    let gap = if k == 0 { "" } else { " " };
                    let name = &self.spec.registers[i].0;
                    let _ = write!(
                        text,
                        "{gap}{name}={:#010x} then {:#010x}",
                        first[k], second[k]
                    );
                }
            }
            (Err(errno), _) | (_, Err(errno)) => text.push_str(refusal(errno)),
        }
        line(&text);
    }

    /// The registers read twice, read once now.
    fn twice_read(&mut self) -> Result<Vec<u32>, i32> {
        let mut regs: Vec<u32> = self
            .spec
            .twice
            .iter()
            .map(|&i| self.spec.registers[i].1)
            .collect();
        self.looker
            .look(&mut regs)
            .map_err(|e| e.raw_os_error().unwrap_or(0))?;
        Ok(regs)
    }
}

/// `ns` as seconds, to the millisecond.
fn seconds(ns: u64) -> String {
    format!("{}.{:03} s", ns / 1_000_000_000, ns / 1_000_000 % 1000)
}

/// Why a look was not read, in words.
fn refusal(errno: i32) -> &'static str {
    match errno {
        libc::EAGAIN => {
            "not read: the controller was runtime-suspended, or its guard register said its clock was \
             gated"
        }
        libc::EPERM => "not read: the daemon lacks CAP_SYS_RAWIO",
        libc::ENOTTY => "not read: the loaded kernel module has no look request",
        libc::ENODEV => "not read: the controller's platform device is not there",
        libc::ENXIO | libc::EINVAL => {
            "not read: a register in the map lies outside the controller's memory resource"
        }
        _ => "not read: the look failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A controller whose word at offset o is `o | 0xc000_0000` plus how many reads it has served,
    /// refusing while `refuse` holds an error number.
    #[derive(Default)]
    struct Fake {
        reads: u32,
        refuse: Arc<Mutex<Option<i32>>>,
    }

    impl Looker for Fake {
        fn look(&mut self, regs: &mut [u32]) -> io::Result<()> {
            if let Some(errno) = *self.refuse.lock().unwrap() {
                return Err(io::Error::from_raw_os_error(errno));
            }
            self.reads += 1;
            for word in regs {
                *word = (*word | 0xc000_0000) + self.reads;
            }
            Ok(())
        }
    }

    fn spec() -> LookSpec {
        LookSpec {
            resource: 0,
            registers: vec![
                ("GOTGCTL".into(), 0),
                ("GINTSTS".into(), 0x14),
                ("DSTS".into(), 0x808),
            ],
            twice: vec![2],
            guard: Some(LookGuard {
                offset: 0xe00,
                mask: 3,
            }),
        }
    }

    static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn clock() -> u64 {
        NOW.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn lines(looks: &mut Looks) -> Vec<String> {
        let mut out = Vec::new();
        looks.record(&mut |line| out.push(line.to_string()));
        out
    }

    #[test]
    fn a_spec_the_module_cannot_read_in_one_request_makes_no_ring() {
        let mut big = spec();
        big.registers = (0..=LOOK_MAX as u32)
            .map(|i| (format!("R{i}"), i * 4))
            .collect();
        assert!(Looks::new(Box::new(Fake::default()), big).is_none());
        let mut none = spec();
        none.registers.clear();
        none.twice.clear();
        assert!(Looks::new(Box::new(Fake::default()), none).is_none());
        let mut past = spec();
        past.twice = vec![3];
        assert!(Looks::new(Box::new(Fake::default()), past).is_none());
    }

    #[test]
    fn the_record_keeps_the_last_four_looks_oldest_first_and_reads_twice() {
        let refuse = Arc::new(Mutex::new(None));
        let fake = Fake {
            reads: 0,
            refuse: refuse.clone(),
        };
        let mut looks = Looks::with_clock(Box::new(fake), spec(), clock).unwrap();
        for n in 1..=6u64 {
            NOW.store(
                n * 5_000_000_000 + 250_000_000,
                std::sync::atomic::Ordering::Relaxed,
            );
            *refuse.lock().unwrap() = (n == 5).then_some(libc::EAGAIN);
            looks.look();
        }
        let out = lines(&mut looks);
        assert_eq!(out.len(), 5, "{out:#?}");
        // Looks 3, 4, 5 (refused) and 6: the reads were 1, 2, 3, then 4 at look 4, none at 5, 5 at 6.
        assert_eq!(
            out[0],
            "controller record: look 1 of 4, at 15.250 s: GOTGCTL=0xc0000003 GINTSTS=0xc0000017 \
             DSTS=0xc000080b"
        );
        assert!(
            out[1].starts_with("controller record: look 2 of 4, at 20.250 s: GOTGCTL=0xc0000004")
        );
        assert!(out[2].starts_with("controller record: look 3 of 4, at 25.250 s: not read: the controller was runtime-suspended"));
        assert!(
            out[3].starts_with("controller record: look 4 of 4, at 30.250 s: GOTGCTL=0xc0000005")
        );
        assert_eq!(
            out[4],
            "controller record: read twice, 1 ms apart, at the stall: DSTS=0xc000080e then 0xc000080f"
        );
    }

    #[test]
    fn a_short_ring_says_how_many_it_has_and_a_refused_twice_read_says_why() {
        let refuse = Arc::new(Mutex::new(None));
        let fake = Fake {
            reads: 0,
            refuse: refuse.clone(),
        };
        let mut looks = Looks::with_clock(Box::new(fake), spec(), clock).unwrap();
        assert_eq!(lines(&mut looks)[0], "controller record: no look was taken");
        looks.look();
        *refuse.lock().unwrap() = Some(libc::ENOTTY);
        let out = lines(&mut looks);
        assert!(
            out[0].starts_with("controller record: look 1 of 1, at "),
            "{out:#?}"
        );
        assert_eq!(
            out[1],
            "controller record: read twice, 1 ms apart, at the stall: not read: the loaded kernel \
             module has no look request"
        );
    }

    #[test]
    fn a_look_allocates_nothing() {
        let mut looks = Looks::new(Box::new(Fake::default()), spec()).unwrap();
        looks.look();
        let ((), count) = lemnos_measure::test_alloc::allocations(|| {
            for _ in 0..10 {
                looks.look();
            }
        });
        assert_eq!(count, 0);
    }
}
