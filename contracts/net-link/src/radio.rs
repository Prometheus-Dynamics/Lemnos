//! A radio link: joining a network as a station or starting one as an access point, leaving it,
//! its signal, and why it went away.
//!
//! A radio is a [`NetLink`](crate::NetLink) (its state, address and counters) and an
//! [`EthernetFrames`](crate::EthernetFrames) (its frames, as Ethernet II frames, which is how a
//! station or access point hands them to the host) like any other link, and a [`RadioLink`] on top.
//! The radio's own driver, whatever library sits behind it, implements the three. Nothing here
//! knows a kind of radio: an 802.11 one is the case the words are taken from.
//!
//! The failure rule for a radio: a link that goes away for any reason but the caller's own
//! [`RadioLink::leave`] is joined again, with a wait that doubles from 1 s and is capped at 8 s,
//! forever. [`Rejoin`] keeps that schedule. A join that the network refuses (a wrong passphrase,
//! no such network) is retried the same way: the network may change.

use lemnos_core::{Result, Status};

/// The longest network name: 32 bytes, as 802.11 carries it.
pub const MAX_SSID: usize = 32;
/// The longest passphrase: 63 characters, or a raw key as 64 hex digits.
pub const MAX_PASSPHRASE: usize = 64;

/// A network's name: 1 to [`MAX_SSID`] bytes. Not always text, so kept as bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ssid {
    bytes: [u8; MAX_SSID],
    len: u8,
}

impl Ssid {
    /// `INVALID_ARGUMENT` for an empty name or one over [`MAX_SSID`] bytes.
    pub fn new(name: &[u8]) -> Result<Self> {
        if name.is_empty() || name.len() > MAX_SSID {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut bytes = [0; MAX_SSID];
        bytes[..name.len()].copy_from_slice(name);
        Ok(Self {
            bytes,
            len: name.len() as u8,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// How the network is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Security {
    /// No passphrase.
    Open,
    /// WPA2 with a passphrase.
    Wpa2Personal,
    /// WPA3 with a passphrase (SAE).
    Wpa3Personal,
    /// Either: WPA3 where the other side has it, WPA2 where it does not.
    Wpa2Wpa3Personal,
}

/// Which side of the network the radio is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadioRole {
    /// It joins a network an access point runs.
    Station,
    /// It runs the network other stations join.
    AccessPoint,
}

/// What [`RadioLink::join`] is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinRequest<'a> {
    pub role: RadioRole,
    pub ssid: Ssid,
    pub security: Security,
    /// Empty for [`Security::Open`], 8 to [`MAX_PASSPHRASE`] bytes otherwise.
    pub passphrase: &'a [u8],
    /// For an access point, the channel to run on. For a station, `None` joins on whichever
    /// channel the network is on.
    pub channel: Option<u8>,
    /// For a station, one access point to join, by its address. `None` takes any access point of
    /// the network.
    pub bssid: Option<[u8; 6]>,
}

impl JoinRequest<'_> {
    /// Checks what can be checked without the radio: `INVALID_ARGUMENT` for a passphrase on an
    /// open network, a missing or wrong-length one on a secured network, or a channel of 0.
    pub fn validate(&self) -> Result<()> {
        let length_ok = match self.security {
            Security::Open => self.passphrase.is_empty(),
            _ => (8..=MAX_PASSPHRASE).contains(&self.passphrase.len()),
        };
        if !length_ok || self.channel == Some(0) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }
}

/// Why the radio is not on a network, or left the one it was on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaveReason {
    /// The caller asked: [`RadioLink::leave`], or a new [`RadioLink::join`].
    Requested,
    /// The other side ended it (802.11 deauthentication or disassociation), with its reason code.
    Ended(u16),
    /// The access point stopped being heard: out of range, or off.
    Lost,
    /// The passphrase or the security did not match.
    Refused,
    /// No network of that name answered.
    NotFound,
    /// Anything else the radio reported, by its own code.
    Other(u16),
}

/// Where the radio stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RadioState {
    /// On no network, and not trying.
    #[default]
    Idle,
    /// Joining (a station), or starting the network (an access point).
    Joining,
    /// On the network: a station joined, or an access point running.
    Joined,
}

/// What a radio says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadioStatus {
    pub state: RadioState,
    /// The role of the network it is on or joining, `None` while idle.
    pub role: Option<RadioRole>,
    pub ssid: Option<Ssid>,
    /// A station's access point, or an access point's own address.
    pub bssid: Option<[u8; 6]>,
    /// The channel in use, `None` while idle.
    pub channel: Option<u8>,
    /// A station's last received signal level, in dBm. `None` for an access point or while idle.
    pub signal_dbm: Option<i8>,
    /// How many stations have joined an access point: 0 for a station.
    pub stations: u16,
    /// Why the radio last left a network, `None` if it never has.
    pub left: Option<LeaveReason>,
    /// How many times it has left one, so a poller sees a leave it would otherwise miss.
    pub leaves: u32,
}

impl RadioStatus {
    /// An idle radio that has never been on a network.
    pub const fn idle() -> Self {
        Self {
            state: RadioState::Idle,
            role: None,
            ssid: None,
            bssid: None,
            channel: None,
            signal_dbm: None,
            stations: 0,
            left: None,
            leaves: 0,
        }
    }
}

impl Default for RadioStatus {
    fn default() -> Self {
        Self::idle()
    }
}

/// A radio link's own calls, next to [`NetLink`](crate::NetLink) and
/// [`EthernetFrames`](crate::EthernetFrames).
pub trait RadioLink {
    /// Starts joining a network (a station) or starting one (an access point), leaving any it is
    /// on first. Returns at once: [`RadioLink::radio_status`] says how it goes. `INVALID_ARGUMENT`
    /// for a request [`JoinRequest::validate`] refuses, `NOT_SUPPORTED` for a role or security
    /// the radio does not have.
    fn join(&mut self, request: &JoinRequest<'_>) -> Result<()>;

    /// Leaves the network, or stops the access point. The radio stays on and idle.
    fn leave(&mut self) -> Result<()>;

    fn radio_status(&mut self) -> Result<RadioStatus>;
}

impl<R: RadioLink + ?Sized> RadioLink for &mut R {
    fn join(&mut self, request: &JoinRequest<'_>) -> Result<()> {
        (**self).join(request)
    }

    fn leave(&mut self) -> Result<()> {
        (**self).leave()
    }

    fn radio_status(&mut self) -> Result<RadioStatus> {
        (**self).radio_status()
    }
}

/// The async twin of [`RadioLink`].
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncRadioLink {
    async fn join_async(&mut self, request: &JoinRequest<'_>) -> Result<()>;
    async fn leave_async(&mut self) -> Result<()>;
    async fn radio_status_async(&mut self) -> Result<RadioStatus>;
}

#[cfg(feature = "async")]
impl<R: AsyncRadioLink + ?Sized> AsyncRadioLink for &mut R {
    async fn join_async(&mut self, request: &JoinRequest<'_>) -> Result<()> {
        (**self).join_async(request).await
    }

    async fn leave_async(&mut self) -> Result<()> {
        (**self).leave_async().await
    }

    async fn radio_status_async(&mut self) -> Result<RadioStatus> {
        (**self).radio_status_async().await
    }
}

/// The first wait before joining again.
pub const REJOIN_FIRST_MS: u64 = 1_000;
/// The longest wait before joining again.
pub const REJOIN_CAP_MS: u64 = 8_000;

/// When to join again after the link went away: 1 s, doubling to 8 s, forever. Feed it each
/// [`RadioStatus`] and ask [`Rejoin::due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rejoin {
    /// The leave count already seen.
    seen: u32,
    attempt: u32,
    next_ms: Option<u64>,
}

impl Rejoin {
    pub const fn new() -> Self {
        Self {
            seen: 0,
            attempt: 0,
            next_ms: None,
        }
    }

    /// Takes in what the radio says at `now_ms`. A leave the caller did not ask for, or a join
    /// that did not take, schedules the next join; being on the network clears the schedule.
    pub fn observe(&mut self, status: &RadioStatus, now_ms: u64) {
        if status.state == RadioState::Joined {
            self.attempt = 0;
            self.next_ms = None;
            self.seen = status.leaves;
            return;
        }
        if status.leaves == self.seen {
            return;
        }
        self.seen = status.leaves;
        if status.left == Some(LeaveReason::Requested) || status.left.is_none() {
            self.attempt = 0;
            self.next_ms = None;
            return;
        }
        let wait = REJOIN_FIRST_MS
            .checked_shl(self.attempt)
            .unwrap_or(REJOIN_CAP_MS)
            .min(REJOIN_CAP_MS);
        self.attempt = self.attempt.saturating_add(1);
        self.next_ms = Some(now_ms.saturating_add(wait));
    }

    /// Whether it is time to call [`RadioLink::join`] again. True once per scheduled join.
    pub fn due(&mut self, now_ms: u64) -> bool {
        match self.next_ms {
            Some(at) if now_ms >= at => {
                self.next_ms = None;
                true
            }
            _ => false,
        }
    }

    /// When the next join is due, if one is.
    pub const fn next_ms(&self) -> Option<u64> {
        self.next_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(reason: LeaveReason, leaves: u32) -> RadioStatus {
        RadioStatus {
            left: Some(reason),
            leaves,
            ..RadioStatus::idle()
        }
    }

    fn joined(leaves: u32) -> RadioStatus {
        RadioStatus {
            state: RadioState::Joined,
            role: Some(RadioRole::Station),
            ssid: Some(Ssid::new(b"bench").unwrap()),
            bssid: Some([2, 0, 0, 0, 0, 1]),
            channel: Some(6),
            signal_dbm: Some(-61),
            leaves,
            ..RadioStatus::idle()
        }
    }

    #[test]
    fn a_lost_link_is_joined_again_doubling_to_eight_seconds_forever() {
        let mut rejoin = Rejoin::new();
        let mut now = 0;
        let mut waits = [0u64; 7];
        for (i, wait) in waits.iter_mut().enumerate() {
            rejoin.observe(&left(LeaveReason::Lost, i as u32 + 1), now);
            let at = rejoin.next_ms().unwrap();
            *wait = at - now;
            assert!(!rejoin.due(at - 1));
            assert!(rejoin.due(at));
            assert!(!rejoin.due(at), "once per scheduled join");
            now = at;
        }
        assert_eq!(waits, [1000, 2000, 4000, 8000, 8000, 8000, 8000]);

        // Being on the network again starts the waits over.
        rejoin.observe(&joined(7), now);
        rejoin.observe(&left(LeaveReason::Ended(7), 8), now);
        assert_eq!(rejoin.next_ms(), Some(now + 1000));
    }

    #[test]
    fn a_refused_or_missing_network_is_retried_and_a_requested_leave_is_not() {
        let mut rejoin = Rejoin::new();
        rejoin.observe(&left(LeaveReason::Refused, 1), 0);
        assert_eq!(rejoin.next_ms(), Some(1000));
        rejoin.observe(&left(LeaveReason::NotFound, 2), 1000);
        assert_eq!(rejoin.next_ms(), Some(3000));

        rejoin.observe(&left(LeaveReason::Requested, 3), 3000);
        assert_eq!(rejoin.next_ms(), None);
        assert!(!rejoin.due(u64::MAX));
        // The same status again changes nothing.
        rejoin.observe(&left(LeaveReason::Requested, 3), 9000);
        assert!(!rejoin.due(u64::MAX));
    }

    #[test]
    fn a_leave_seen_twice_is_counted_once() {
        let mut rejoin = Rejoin::new();
        rejoin.observe(&left(LeaveReason::Lost, 1), 0);
        rejoin.observe(&left(LeaveReason::Lost, 1), 500);
        assert_eq!(rejoin.next_ms(), Some(1000));
    }

    #[test]
    fn names_and_requests_are_checked() {
        assert!(Ssid::new(b"").is_err());
        assert!(Ssid::new(&[b'a'; 33]).is_err());
        assert_eq!(Ssid::new(&[0xff; 32]).unwrap().as_bytes(), &[0xff; 32]);
        let ssid = Ssid::new(b"bench").unwrap();
        let request = |security, passphrase: &'static [u8], channel| JoinRequest {
            role: RadioRole::AccessPoint,
            ssid,
            security,
            passphrase,
            channel,
            bssid: None,
        };
        assert!(request(Security::Open, b"", Some(6)).validate().is_ok());
        assert!(
            request(Security::Open, b"secret12", None)
                .validate()
                .is_err()
        );
        assert!(
            request(Security::Wpa2Personal, b"short", None)
                .validate()
                .is_err()
        );
        assert!(
            request(Security::Wpa3Personal, b"long enough", None)
                .validate()
                .is_ok()
        );
        assert!(
            request(Security::Wpa2Wpa3Personal, &[b'k'; 65], None)
                .validate()
                .is_err()
        );
        assert!(request(Security::Open, b"", Some(0)).validate().is_err());
    }
}
