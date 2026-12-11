//! The Orion precheck: the board's `system.security-precondition/1` stakeholder for the security
//! switch, answered by Orion (`docs/slots.md`, "The Orion precheck").
//!
//! The driver asks Orion's `security_precheck` for a change to on or off, and answers in the words of
//! the contract: one `missing:` or `busy:` line for each thing against the change, and nothing when
//! nothing is.
//!
//! Orion's session is not `Send`, so it lives on a worker thread of its own, which the driver talks to
//! over channels. The worker connects to the comm core the board names (`address`, as `ORION_ADDRESS`
//! names it; unset, the board's own socket), and never gives up:
//!
//! - Connecting is retried on a backoff (1 s, doubling, capped at 8 s). While it is not connected the
//!   device's health is `Degraded`, and a precheck says it did not answer.
//! - Each call to Orion has a deadline of [`CALL`] (its reply timeout), and the driver waits for the
//!   reply for [`WAIT`], under the host's 2 s call deadline. A call that times out, is refused, or loses
//!   its session says `missing: orion: it did not answer (<why>)`. A lost session is dropped, and the
//!   worker reconnects at once. A call is never retried.
//! - Between calls the worker serves the session every 2 s: it answers Orion's pings, and a
//!   session that was lost (Orion restarted) is found and made again before a call needs it.
//! - A node below the precheck's interface level says which level it needs and which it speaks.
//!
//! The device has no boot-side mark (`apply` does nothing): Orion keeps no mark for the switch.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use lemnos_contract_security_precondition::{SecurityPrecondition, TEXT_MAX};
use lemnos_contract_system_operator::{NAME_MAX, Operator};
use lemnos_core::{Config, ConfigError, Health, Key, Kind, Lifecycle, Result, Status, driver};
use orion::node::{Enrollment, OperatorState, SecurityTo};
use orion::{Address, ClientError, Error, Options, Orion, Roles};

/// The name the worker's session says itself as to the comm core.
const NAME: &str = "lemnos-orion-precheck";
/// Orion's interface level that has the precheck (`orion_connect::Feature::SecurityPrecheck`).
pub const NEEDS_LEVEL: u16 = 5;
/// The reply timeout of one call to Orion, and of one connect.
pub const CALL: Duration = Duration::from_millis(1500);
/// How long the driver waits for the worker's reply: the call's own timeout and a margin, under the
/// host's 2 s call deadline.
pub const WAIT: Duration = Duration::from_millis(1700);
const FIRST_NS: u64 = 1_000_000_000;
const CAP_NS: u64 = 8_000_000_000;
/// How often the worker serves the session between calls: it answers Orion's pings, and finds a
/// session that was lost. Orion calls a session quiet after 6 s.
const SERVE: Duration = Duration::from_secs(2);
const KEYS: &[Key] = &[Key::optional("address", Kind::Str)];

/// The delay before the next connect after `failures` failures in a row: 1 s, doubling, capped at 8 s.
#[must_use]
pub fn delay_ns(failures: u32) -> u64 {
    let doubled = FIRST_NS.saturating_mul(1u64 << failures.saturating_sub(1).min(16));
    doubled.min(CAP_NS)
}

/// The answer for one call's outcome, as the contract's text: `missing:` lines for what is against the
/// change, the empty text when nothing is. Each error is named, never swallowed.
#[must_use]
pub fn answer_for(outcome: std::result::Result<Vec<String>, Error>) -> String {
    match outcome {
        Ok(lines) => lines.join("\n"),
        Err(Error::Client(ClientError::Level { needs, node, .. })) => format!(
            "missing: orion: the node speaks interface level {node}; the precheck needs level {needs}"
        ),
        Err(error) => did_not_answer(&error.to_string()),
    }
}

/// The reason a precheck gives when Orion did not answer.
#[must_use]
pub fn did_not_answer(why: &str) -> String {
    format!("missing: orion: it did not answer ({why})")
}

/// Whether a call's outcome ends the session: a call that did not come back, or a lost one. A level
/// answer does not: the node is there and answers.
fn ends_session(outcome: &std::result::Result<Vec<String>, Error>) -> bool {
    matches!(outcome, Err(error) if !matches!(error, Error::Client(ClientError::Level { .. })))
}

/// Whether an enrolment's error means the session is gone: Orion's refusal of the enrolment
/// itself (`denied`, an older level) leaves the session as it was.
fn is_lost(error: &Error) -> bool {
    matches!(error, Error::Client(ClientError::Lost))
}

/// The `system.operator/1` answer for an enrolment: the operator's line, or `refused:` and why.
#[must_use]
pub fn enrolled_answer(
    key: &[u8; 32],
    name: &str,
    outcome: std::result::Result<Enrollment, Error>,
) -> String {
    match outcome {
        Ok(enrolled) => operator_line(key, name, &enrolled),
        Err(Error::Client(ClientError::Level { needs, node, .. })) => format!(
            "refused: orion: the node speaks interface level {node}; enrolling with everything needs level {needs}"
        ),
        Err(error) => format!("refused: orion: {error}"),
    }
}

/// `operator <name> <fingerprint> <state> <may>`: the fingerprint is the operator's key's, as
/// Orion writes it; `may` is `everything`, or the rights it has, or `nothing`.
#[must_use]
pub fn operator_line(key: &[u8; 32], name: &str, enrolled: &Enrollment) -> String {
    let state = match enrolled.state {
        OperatorState::Enrolled => "enrolled",
        OperatorState::Pending => "pending",
        OperatorState::Revoked => "revoked",
        _ => "unknown",
    };
    let may = if enrolled.read && enrolled.all_actions {
        "everything".to_owned()
    } else {
        let mut rights = Vec::new();
        if enrolled.read {
            rights.push("read".to_owned());
        }
        if enrolled.all_actions {
            rights.push("actions:all".to_owned());
        } else if !enrolled.actions.is_empty() {
            rights.push(format!("actions:{}", enrolled.actions.join("+")));
        }
        if rights.is_empty() {
            "nothing".to_owned()
        } else {
            rights.join(",")
        }
    };
    let name: String = name
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect();
    format!(
        "operator {name} {} {state} {may}",
        orion_identity::fingerprint(key)
    )
}

fn address<'a>(cfg: &Config<'a>) -> std::result::Result<Address, ConfigError<'a>> {
    match cfg.str("address") {
        None | Some("") => Ok(Address::default()),
        Some(text) => text.parse().map_err(|_| {
            ConfigError::new(
                "address",
                "not an Orion address (a unix:<path> or a socket path)",
            )
        }),
    }
}

fn connect(address: &Address) -> std::result::Result<Orion, Error> {
    Orion::connect_once(
        address,
        NAME,
        Options {
            roles: Roles::CLIENT,
            timeout: CALL,
            ..Options::default()
        },
    )
}

struct Call {
    seq: u64,
    ask: Ask,
}

/// What the worker is asked: a precheck for the switch, or an operator's enrolment.
enum Ask {
    Precheck(bool),
    Enroll { key: [u8; 32], name: String },
}

struct Reply {
    seq: u64,
    text: String,
}

/// The worker: owns the session, connects on the backoff, answers each call, and stops when the driver
/// is dropped.
fn serve(
    address: Address,
    calls: mpsc::Receiver<Call>,
    replies: mpsc::Sender<Reply>,
    connected: Arc<AtomicBool>,
    failures: Arc<AtomicU32>,
) {
    let mut orion: Option<Orion> = None;
    let mut next_try = Instant::now();
    loop {
        if orion.is_none() && Instant::now() >= next_try {
            match connect(&address) {
                Ok(session) => {
                    orion = Some(session);
                    failures.store(0, Ordering::Relaxed);
                    connected.store(true, Ordering::Relaxed);
                }
                Err(_) => {
                    let n = failures.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                    next_try = Instant::now() + Duration::from_nanos(delay_ns(n));
                }
            }
        }
        let wait = if orion.is_some() {
            SERVE
        } else {
            next_try.saturating_duration_since(Instant::now())
        };
        match calls.recv_timeout(wait) {
            Ok(call) => {
                let (text, lost) = match (orion.as_ref(), &call.ask) {
                    (None, Ask::Precheck(_)) => {
                        (did_not_answer("not connected; trying again"), false)
                    }
                    (None, Ask::Enroll { .. }) => (
                        "refused: orion: not connected; trying again".to_owned(),
                        false,
                    ),
                    (Some(session), Ask::Precheck(on)) => {
                        let to = if *on { SecurityTo::On } else { SecurityTo::Off };
                        let outcome: std::result::Result<Vec<String>, Error> =
                            session.security_precheck(to);
                        let lost = ends_session(&outcome);
                        (answer_for(outcome), lost)
                    }
                    (Some(session), Ask::Enroll { key, name }) => {
                        let outcome = session.enroll_with_everything(*key, name);
                        let lost = matches!(&outcome, Err(error) if is_lost(error));
                        (enrolled_answer(key, name, outcome), lost)
                    }
                };
                if lost {
                    orion = None;
                    connected.store(false, Ordering::Relaxed);
                    failures.store(0, Ordering::Relaxed);
                    next_try = Instant::now();
                }
                if replies
                    .send(Reply {
                        seq: call.seq,
                        text,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // A session lost between calls is found here, so the next call finds a new one.
                if orion
                    .as_ref()
                    .is_some_and(|session| !serve_session(session))
                {
                    orion = None;
                    connected.store(false, Ordering::Relaxed);
                    failures.store(0, Ordering::Relaxed);
                    next_try = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Takes in what Orion has sent, and answers it. Whether the session still stands.
fn serve_session(session: &Orion) -> bool {
    loop {
        match session.pump(Duration::ZERO) {
            Ok(true) => {}
            Ok(false) => return true,
            Err(_) => return false,
        }
    }
}

#[driver("orion-precheck", provides = [SecurityPrecondition, Operator])]
pub struct OrionPrecheck {
    calls: mpsc::Sender<Call>,
    replies: mpsc::Receiver<Reply>,
    seq: u64,
    connected: Arc<AtomicBool>,
}

impl Lifecycle for OrionPrecheck {
    type Needs = OrionPrecheckNeeds;

    fn start(_needs: OrionPrecheckNeeds, cfg: &Config<'_>) -> Result<Self> {
        let address = address(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
        let (calls, call_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let connected = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(AtomicU32::new(0));
        let worker_connected = Arc::clone(&connected);
        thread::Builder::new()
            .name("orion-precheck".to_owned())
            .spawn(move || serve(address, call_rx, reply_tx, worker_connected, failures))
            .map_err(|_| Status::NO_MEMORY)?;
        Ok(Self {
            calls,
            replies,
            seq: 0,
            connected,
        })
    }

    fn check_config<'a>(cfg: &Config<'a>) -> std::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        address(cfg).map(|_| ())
    }

    fn health(&self) -> Health {
        if self.connected.load(Ordering::Relaxed) {
            Health::Ok
        } else {
            Health::Degraded("orion: not connected; trying again")
        }
    }
}

impl OrionPrecheck {
    /// Asks the worker, and waits for the reply to this call, for at most [`WAIT`]. A reply to an
    /// earlier call (one that timed out) is dropped by its number.
    fn ask(&mut self, on: bool) -> String {
        self.call(Ask::Precheck(on)).unwrap_or_else(did_not_answer)
    }

    /// Sends `ask` to the worker and waits for its answer, within the call's deadline.
    fn call(&mut self, ask: Ask) -> std::result::Result<String, &'static str> {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if self.calls.send(Call { seq, ask }).is_err() {
            return Err("the Orion session has stopped");
        }
        let until = Instant::now() + WAIT;
        loop {
            let wait = until.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(wait) {
                Ok(reply) if reply.seq == seq => return Ok(reply.text),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err("no answer within the call's deadline");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the Orion session has stopped");
                }
            }
        }
    }
}

impl SecurityPrecondition for OrionPrecheck {
    fn precondition(&mut self, on: bool, into: &mut [u8]) -> Result<usize> {
        let mut text = self.ask(on);
        if text.is_empty() {
            return Ok(0);
        }
        text.push('\n');
        let bytes = text.as_bytes();
        // A reply that does not fit is cut at a whole line where one fits, so the lines that remain
        // still say what is against the change.
        let n = if bytes.len() <= into.len() {
            bytes.len()
        } else {
            let limit = TEXT_MAX.min(into.len());
            into[..limit]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(limit, |at| at + 1)
        };
        into[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn apply(&mut self, _on: bool) -> Result<()> {
        // Orion keeps no boot-side mark for the switch.
        Ok(())
    }
}

/// Enrols an operator through Orion, so turning the switch on does not shut the person out.
impl Operator for OrionPrecheck {
    fn enroll_everything(
        &mut self,
        public_key: &[u8],
        name: &str,
        into: &mut [u8],
    ) -> Result<usize> {
        let text = match (<[u8; 32]>::try_from(public_key).ok(), name.trim()) {
            (None, _) => "refused: the public key is not 32 bytes".to_owned(),
            (_, "") => "refused: the operator has no name".to_owned(),
            (_, name) if name.len() > NAME_MAX => {
                format!("refused: the name is longer than {NAME_MAX} bytes")
            }
            (Some(key), name) => self
                .call(Ask::Enroll {
                    key,
                    name: name.to_owned(),
                })
                .unwrap_or_else(|why| format!("refused: orion: it did not answer ({why})")),
        };
        let bytes = text.as_bytes();
        into.get_mut(..bytes.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orion::Feature;

    #[test]
    fn the_backoff_doubles_to_the_cap_and_stays_there() {
        let delays: Vec<u64> = (1..=6).map(|n| delay_ns(n) / 1_000_000_000).collect();
        assert_eq!(delays, [1, 2, 4, 8, 8, 8]);
    }

    #[test]
    fn no_line_is_a_yes() {
        assert_eq!(answer_for(Ok(Vec::new())), "");
    }

    #[test]
    fn each_line_of_orion_is_a_no_reason() {
        let lines = vec!["missing: orion: nobody but root could get in".to_owned()];
        assert_eq!(
            answer_for(Ok(lines)),
            "missing: orion: nobody but root could get in"
        );
    }

    #[test]
    fn a_level_below_the_precheck_says_needed_and_seen() {
        let level = Error::Client(ClientError::Level {
            feature: Feature::SecurityPrecheck,
            needs: NEEDS_LEVEL,
            node: 3,
        });
        assert_eq!(
            answer_for(Err(level)),
            "missing: orion: the node speaks interface level 3; the precheck needs level 5"
        );
    }

    #[test]
    fn any_other_error_is_did_not_answer_with_why() {
        let text = answer_for(Err(Error::Client(ClientError::Lost)));
        assert!(
            text.starts_with("missing: orion: it did not answer ("),
            "{text}"
        );
        assert!(text.ends_with(')'), "{text}");
    }

    #[test]
    fn a_lost_session_ends_but_a_level_answer_does_not() {
        let lost: std::result::Result<Vec<String>, Error> = Err(Error::Client(ClientError::Lost));
        let level: std::result::Result<Vec<String>, Error> =
            Err(Error::Client(ClientError::Level {
                feature: Feature::SecurityPrecheck,
                needs: NEEDS_LEVEL,
                node: 0,
            }));
        assert!(ends_session(&lost));
        assert!(!ends_session(&level));
        assert!(!ends_session(&Ok(Vec::new())));
    }
}
