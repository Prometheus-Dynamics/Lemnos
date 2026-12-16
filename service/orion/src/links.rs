//! Offers a USB function's bulk endpoints to the comm core as a link.
//!
//! lemnosd lends the bulk pair to one connection at a time, with a third descriptor, END. This
//! thread holds them, sends a `LinkOffer` with the pair to the comm core over the board's socket,
//! and keeps the hold while the gadget is up. The pair goes as `[read, write]`: the OUT endpoint's
//! file first (the host's writes, which the comm core reads), then the IN endpoint's.
//!
//! END is the hold's own word, and the only one that ends it. It reads EOF or hangs up when the hold is
//! over: the device was switched off, reloaded or shut down, the gadget came down (a stall, a let-go, a
//! failure), or the host let its configuration go. This thread gives all three back, and the comm core,
//! told by the same END, lets go of its copies at once instead of waiting to hit an error. The gadget's
//! state is watched for the first offer and said in the log, and never ends a hold: a daemon that has just
//! started reads as down until its gadget takes the link up, while the hold goes on. Letting go here then
//! would leave the comm core alone holding the pair, and every later ask refused as held.
//! Once the gadget is up and configured again,
//! the pair is taken afresh and offered with a new `LinkOffer` under the same link name: that is what the
//! comm core waits for to start the link again. No file of the function is held while the gadget is down,
//! so nothing stands in the way of its recovery. A restart of lemnosd does not end the hold: the daemon
//! keeps END's write end in the service manager's store with the gadget's files, so END stays open, the
//! watch is made again on the next daemon, and the host's session goes on.
//!
//! The comm session is open for the whole hold, and the comm core takes a session it has not heard from for
//! its idle time as quiet. So every wait of the hold pumps it: the session's pings go out at half a heartbeat
//! (no more than a quarter of the idle time), and what the comm core sends is drained. Failures wait at 1 s,
//! doubling, capped at 8 s, and never give up.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_client::{Error, Session, UsbEndpointsEnd};
use lemnos_linux_stream::LinuxStreams;
use orion_connect::{Options, Session as Comm};
use orion_msg_session::{LinkOffer, LinkTaken, LinkTransport};
use orion_wire::Body;
use rustix::event::{PollFd, PollFlags};

use crate::config::{Config, Link};
use crate::log;

/// The name this thread gives lemnosd, and the two connections it keeps there.
const LEMNOSD_NAME: &str = "orion-links";
const LEMNOSD_WATCH_NAME: &str = "orion-links-watch";
/// The name this thread gives the comm core.
const COMM_NAME: &str = "lemnos-orion-links";
/// The tag of the device's contract.
const TAG: &str = "usb.function/1";
/// The `state` method of `usb.function/1`: `up`, `configured`, `suspended`, `request_pending`.
const STATE: u16 = 4;
const FIRST: Duration = Duration::from_secs(1);
const CAP: Duration = Duration::from_secs(8);

/// What the bridge says once at start when no link is configured: an image that forgot
/// `LEMNOS_ORION_LINKS` shows it in the log, not by a link that never comes.
pub const NONE_CONFIGURED: &str =
    "no USB link is configured (LEMNOS_ORION_LINKS is unset): none is offered";

/// The line to log once at start, if `links` is empty.
#[must_use]
pub fn start_notice(links: &[Link]) -> Option<&'static str> {
    links.is_empty().then_some(NONE_CONFIGURED)
}

/// Offers `link`'s device's endpoints for as long as the process runs.
pub fn run(config: &Config, link: &Link) {
    let mut wait = FIRST;
    loop {
        match hold(config, link) {
            // The gadget went down: the hold ended with it, and the next offer starts over.
            Ok(()) => wait = FIRST,
            Err(error) => {
                log(&format!("link {}: {error}", link.link));
                wait = wait.saturating_mul(2).min(CAP);
            }
        }
        std::thread::sleep(wait);
    }
}

/// Holds the pair and offers it, until the gadget goes down. `Ok` then; `Err` when the offer
/// could not be made or the comm core refused it. Either way the hold is given up with the session.
pub fn hold(config: &Config, link: &Link) -> Result<(), String> {
    let mut lemnos = Session::connect(&config.lemnosd_socket, LEMNOSD_NAME)
        .map_err(|error| format!("lemnosd: {error}"))?;
    let index = lemnos
        .list()
        .map_err(|error| format!("listing devices: {error}"))?
        .into_iter()
        .find(|device| device.name == link.device)
        .map(|device| device.index)
        .ok_or_else(|| format!("no device {:?} on lemnosd", link.device))?;

    // The gadget's state comes on a second connection, so the hold's own is never read by it.
    let mut watch = watch_of(config, link)?;
    wait_for_ready(&mut watch)?;

    let UsbEndpointsEnd { out, input, end } = lemnos
        .usb_endpoints_end(index, Arc::new(LinuxStreams))
        .map_err(|error| format!("taking the endpoints: {error}"))?;
    // The comm session stays open for the whole hold, so every wait below pumps it: the comm core
    // takes a session it has not heard from for its idle time as quiet.
    let mut comm = offer(config, link, &out, &input, &end)?;
    log(&format!("link {}: offered the endpoints", link.link));
    // OUT and IN are closed here: the comm core holds its own copies, and END's. This hold keeps
    // END too: it is what says the hold is over for good.
    drop((out, input));

    // The watch may end under the hold: a rebind of the gadget that keeps the link (the hold
    // goes on, END stays open) is not the hold's end. Only END says that; the watch is made again.
    let mut watch = Some(watch);
    let mut wait = FIRST;
    let ended = loop {
        match watch.as_mut() {
            Some(session) => match wait_while_held(&mut comm, session, link, &end)? {
                Held::Over => break true,
                Held::WatchFailed(error) => {
                    log(&format!(
                        "link {}: {error}; the hold is kept and the watch made again",
                        link.link
                    ));
                    watch = None;
                }
            },
            None => match watch_of(config, link) {
                Ok(again) => {
                    watch = Some(again);
                    wait = FIRST;
                }
                Err(error) => {
                    log(&format!("link {}: {error}", link.link));
                    if held_for(&mut comm, &end, wait)? {
                        break true;
                    }
                    wait = wait.saturating_mul(2).min(CAP);
                }
            },
        }
    };
    lemnos
        .usb_endpoints_release(index)
        .or_else(|error| match error {
            // Already ended by the service when the hold went; or the hold was a daemon's before
            // this one, which this connection never had and the daemon ends itself; or there is
            // no daemon to tell right now, and the next one ends a hold that is over by itself.
            Error::Refused { .. } | Error::Disconnected => Ok(()),
            other => Err(format!("releasing the endpoints: {other}")),
        })?;
    if ended {
        log(&format!("link {}: the endpoints' hold is over", link.link));
    }
    Ok(())
}

/// A connection that watches the gadget's state.
fn watch_of(config: &Config, link: &Link) -> Result<Session, String> {
    let mut watch = Session::connect(&config.lemnosd_socket, LEMNOSD_WATCH_NAME)
        .map_err(|error| format!("lemnosd: {error}"))?;
    let mut handle = watch
        .open(&link.device, TAG)
        .map_err(|error| format!("opening {:?}: {error}", link.device))?;
    watch
        .subscribe(&mut handle, STATE, 100_000, true)
        .map_err(|error| format!("watching {:?}: {error}", link.device))?;
    Ok(watch)
}

/// Whether END reads EOF or hangs up: the hold is over for good. Never blocks.
fn over(end: &OwnedFd) -> bool {
    let mut fds = [PollFd::new(end, PollFlags::IN)];
    let now = rustix::fs::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match rustix::event::poll(&mut fds, Some(&now)) {
        Ok(_) => !fds[0].revents().is_empty(),
        Err(_) => false,
    }
}

/// Waits until the gadget is ready (`up` and the host has chosen its configuration), and returns when it
/// is. The pair is offered only to a configured host: the comm core's reader takes an endpoint that is not
/// enabled as its own reading, so the first offer waits for the host.
fn wait_for_ready(watch: &mut Session) -> Result<(), String> {
    // The state record is a block: its length, then its four bools, `up` and `configured` first.
    let mut state = [0u8; 64];
    loop {
        match watch.next_value(&mut state, Duration::from_secs(1)) {
            Ok(Some(info)) => {
                let body = state.get(4..info.len).unwrap_or(&[]);
                if let [up, configured, ..] = body
                    && *up != 0
                    && *configured != 0
                {
                    return Ok(());
                }
            }
            Ok(None) => {}
            Err(error) => return Err(format!("watching the gadget: {error}")),
        }
    }
}

/// What a wait while the hold is kept came to.
enum Held {
    /// END says the hold is over for good.
    Over,
    /// The gadget's state could not be read: the watch is made again.
    WatchFailed(String),
}

/// Holds the endpoints while END says the hold is not over. `Held::Over` when it says it is: the caller
/// gives the pair back and offers it afresh once the gadget is configured again. What the gadget's state
/// says is logged, and ends nothing (see the module's header).
/// Each wait for the gadget's state is bounded by the pump period, so the comm session is pumped at
/// least that often.
fn wait_while_held(
    comm: &mut Comm,
    watch: &mut Session,
    link: &Link,
    end: &OwnedFd,
) -> Result<Held, String> {
    let period = pump_period(comm);
    // The state record is a block: its length, then its four bools, `up` and `configured` first.
    let mut state = [0u8; 64];
    let mut ready: Option<bool> = None;
    loop {
        if over(end) {
            return Ok(Held::Over);
        }
        pump(comm)?;
        match watch.next_value(&mut state, period) {
            Ok(Some(info)) => {
                let body = state.get(4..info.len).unwrap_or(&[]);
                if let [up, configured, ..] = body {
                    let now = *up != 0 && *configured != 0;
                    if ready != Some(now) {
                        ready = Some(now);
                        let state = if now {
                            "configured"
                        } else {
                            "down or unconfigured: the hold is kept unless END says it is over"
                        };
                        log(&format!("link {}: the gadget is {state}", link.link));
                    }
                }
            }
            Ok(None) => {}
            Err(error) => return Ok(Held::WatchFailed(format!("watching the gadget: {error}"))),
        }
    }
}

/// How long the hold waits between pumps of the comm session: half its heartbeat, the cadence of its
/// pings, and no more than a quarter of its idle time, as the publisher's wait does (`publish.rs`).
fn pump_period(comm: &Comm) -> Duration {
    let welcomed = comm.welcomed();
    (welcomed.heartbeat / 2)
        .min(welcomed.idle / 4)
        .max(Duration::from_millis(10))
}

/// Pumps the comm session: answers and sends its pings, and drains what it has. Nothing is asked of
/// the comm core while the hold waits, so what it sends is dropped. An error is the session's loss.
fn pump(comm: &mut Comm) -> Result<(), String> {
    while comm
        .next(Duration::ZERO)
        .map_err(|error| format!("the comm core: {error}"))?
        .is_some()
    {}
    Ok(())
}

/// Waits `wait` while the hold is kept, pumping the comm session as it goes. `Ok(true)` if END says the
/// hold is over for good before the time is up.
fn held_for(comm: &mut Comm, end: &OwnedFd, wait: Duration) -> Result<bool, String> {
    let until = Instant::now() + wait;
    let period = pump_period(comm);
    loop {
        if over(end) {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= until {
            return Ok(false);
        }
        std::thread::sleep(period.min(until - now));
        pump(comm)?;
    }
}

/// Sends the offer to the comm core, with the descriptors as `[read, write, END]`: the OUT
/// endpoint, the IN endpoint, then END, which reads EOF once the hold is over for good (the comm
/// core takes two or three). Returns the comm core's session, which stays open with the link.
fn offer(
    config: &Config,
    link: &Link,
    out: &OwnedFd,
    input: &OwnedFd,
    end: &OwnedFd,
) -> Result<Comm, String> {
    let mut comm = Comm::connect(&config.orion, COMM_NAME, Options::default())
        .map_err(|error| format!("the comm core: {error}"))?;
    let offer = LinkOffer {
        link: &link.link,
        transport: LinkTransport::Endpoints,
        interface: 0,
        endpoint_in: 0,
        endpoint_out: 0,
    };
    let seq = comm
        .send_with_fds(&offer, &[out.as_fd(), input.as_fd(), end.as_fd()])
        .map_err(|error| format!("offering the endpoints: {error}"))?;
    // Taken only once the comm core answers LinkTaken; a refusal (no such link, say) is an error.
    comm.answer(seq, <LinkTaken as Body>::KIND)
        .map_err(|error| format!("the comm core refused the endpoints: {error}"))?;
    Ok(comm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_configured_link_is_said_once_and_a_configured_one_is_not() {
        assert_eq!(
            start_notice(&[]),
            Some("no USB link is configured (LEMNOS_ORION_LINKS is unset): none is offered")
        );
        let link = Link {
            device: "gadget".to_owned(),
            link: "orion-link".to_owned(),
        };
        assert_eq!(start_notice(&[link]), None);
    }
}
