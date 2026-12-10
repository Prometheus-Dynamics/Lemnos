//! The lemnosd side. One blocking connection on a thread of its own, because lemnosd's blocking
//! client is the one that reports device events and connection state.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use std::time::Instant;

use lemnos_client::{Client, DaemonHealth, DeviceEntry, DeviceState, Error, Event, Handle};
use lemnos_core::ItemKind;
use lemnos_wire::text::{method_of, shape_name};
use lemnos_wire::{DeviceDescription, OwnedItem, OwnedMethod, OwnedShape};

use crate::backoff::Backoff;
use crate::hello;
use crate::mirror::{ControlSpec, DeviceSpec, ItemSpec, Mirror, Status};
use crate::values::{self, CompiledReader, Plain, Reading, plain_of};
use crate::{LEMNOSD_NAME, Shared, log};

/// How long one wait for a value lasts. The loop checks for stop and for a lost connection
/// between waits.
const WAIT: Duration = Duration::from_millis(200);
/// The largest reply lemnos-ctl reads. Items reply with a few bytes.
const REPLY_MAX: usize = 64 * 1024;
/// How long a `BUSY` description is asked again, `BUSY_WAIT` apart: by the clock, so a daemon
/// slowed by a loaded machine gets the same time as an idle one.
const BUSY_WAIT: Duration = Duration::from_millis(2);
const BUSY_BOUND: Duration = Duration::from_secs(1);
/// How often the identity device's facts are read again. Its slot files are read on each read,
/// so a change of the running slot reaches Orion within this time.
const FACTS_EVERY: Duration = Duration::from_secs(2);
/// How often the daemon's own liveness and device health summary is polled when no device event
/// wakes the loop.
const HEALTH_EVERY: Duration = Duration::from_secs(2);
/// The period a method that answers a series of samples (`#[samples]`) is subscribed at, in place
/// of the bridge's period: shorter than any read floor, so lemnosd reads it at its board's read
/// floor (10 ms by default) and, as the subscription asks only for changes, sends each new sample.
/// Samples faster than the floor are coalesced to the newest.
pub const SAMPLES_PERIOD: Duration = Duration::from_micros(1);
/// Maximum already-queued values drained before waking the publisher once. Bounds work per loop
/// turn while coalescing simultaneous multi-device replies into a single wake.
const VALUE_BURST_MAX: usize = 32;

/// Reads the daemon's health summary, returning `None` when the service predates `DAEMON_HEALTH`.
fn read_health(client: &Client) -> Result<Option<DaemonHealth>, Error> {
    match client.health() {
        Ok(health) => Ok(Some(health)),
        Err(error) if transient(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

/// A value item planned at discovery, subscribed on `lemnosd` only while its Orion `values` topic
/// has at least one subscriber (`READ-WHEN-WATCHED`).
#[derive(Debug, Clone)]
struct PlannedItem {
    device: u32,
    device_name: String,
    item: usize,
    item_name: String,
    tag: String,
    method_id: u16,
    shape: OwnedShape,
    field: Option<String>,
    exponent: i8,
    plain: Plain,
    out_buffer: bool,
    /// The item reads a series of samples: it is subscribed at [`SAMPLES_PERIOD`].
    samples: bool,
}

/// The period a method of `items` is subscribed at: `samples_period` when any of its items reads
/// a series of samples, the bridge's own `period` otherwise.
fn period_for(items: &[&PlannedItem], period: Duration, samples_period: Duration) -> Duration {
    if items.iter().any(|item| item.samples) {
        samples_period
    } else {
        period
    }
}

/// How to turn one subscription's reply into values: one method's reply, for every item that
/// reads that method (the three axes of a vector, say), so one sample is one reply and one wake of
/// the publisher.
#[derive(Debug)]
struct Route {
    /// lemnosd's index for the device: the mirror finds the device by it.
    device: u32,
    items: Vec<RouteItem>,
}

/// How to turn a reply into a value for one item.
#[derive(Debug)]
struct RouteItem {
    item: usize,
    reader: CompiledReader,
    plain: Plain,
    out_buffer: bool,
    /// Whether a reply that did not read has been logged, so a bad device logs once.
    reported: bool,
}

/// The identity device's `facts` method, asked for on a timer: what the board's `hello.*`
/// facts are now.
struct IdentityRead {
    device: String,
    handle: Handle,
    method: u16,
    next: Instant,
    /// Whether a failure to read has been logged, so a device that stays absent logs once.
    reported: bool,
}

impl IdentityRead {
    /// Opens the identity device's contract. `None` when the call is not possible now.
    fn open(client: &Client, device: &str, method: u16) -> Result<Option<Self>, Error> {
        match client.open_tag(device, hello::IDENTITY_TAG) {
            Ok(handle) => Ok(Some(Self {
                device: device.to_owned(),
                handle,
                method,
                next: Instant::now(),
                reported: false,
            })),
            Err(error) if transient(&error) => Err(error),
            Err(_) => Ok(None),
        }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    /// Reads the facts now. `None` when they cannot be read: then none of the identity facts is
    /// published. A lost connection is an error, as it is for values.
    fn read(
        &mut self,
        client: &Client,
        reply: &mut [u8],
    ) -> Result<Option<Vec<(String, String)>>, Error> {
        self.next = Instant::now() + FACTS_EVERY;
        // An out-buffer method takes its capacity first, as the typed client sends it.
        let args = hello::FACTS_CAPACITY.to_le_bytes();
        match client.call(&mut self.handle, self.method, &args, reply) {
            Ok(len) => {
                self.reported = false;
                Ok(std::str::from_utf8(&reply[..len]).ok().map(hello::parse))
            }
            Err(error) if transient(&error) => Err(error),
            Err(error) => {
                if !self.reported {
                    self.reported = true;
                    log(&format!(
                        "{}: facts not read ({error}); its facts are not published until they are",
                        self.device
                    ));
                }
                Ok(None)
            }
        }
    }
}

/// Keeps the mirror in step with lemnosd until the shared state is stopped. Each time the
/// connection is lost, the devices are removed from the mirror and the connection is made again.
pub fn run(socket: &Path, shared: &Shared, period: Duration, samples_period: Duration) {
    let mut backoff = Backoff::new();
    while !shared.stopping() {
        let client = Client::connecting(socket, LEMNOSD_NAME);
        match session(&client, shared, &mut backoff, period, samples_period) {
            // A device that could not be described is running now: read every device again
            // on a fresh connection. The list the mirror holds stays until the new one
            // replaces it.
            Ok(Ended::Undescribed) => continue,
            Ok(Ended::Stopped) => {}
            Err(error) => log(&format!("lemnosd: {error}; retrying")),
        }
        shared.with(|mirror| {
            if !mirror.is_empty() {
                mirror.set_devices(Vec::new(), None);
            }
            mirror.set_health(DaemonHealth::default());
        });
        shared.changed();
        if shared.stopping() {
            break;
        }
        std::thread::sleep(backoff.next_delay());
    }
}

/// How a session ended, when the connection did not.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Stopped,
    /// A device that was not described at discovery has started running.
    Undescribed,
}

/// One connection's life: discover, then forward values and events until the connection ends.
fn session(
    client: &Client,
    shared: &Shared,
    backoff: &mut Backoff,
    period: Duration,
    samples_period: Duration,
) -> Result<Ended, Error> {
    // What is kept below belongs to this connection. The client makes a lost one again by itself, at
    // once when it can, so its count of them is what says this one is over.
    let connection = client.generation();
    let (specs, planned, undescribed, identity_device) = discover(client)?;
    let mut routes: HashMap<u64, Route> = HashMap::new();
    let mut active: HashMap<u32, Vec<u64>> = HashMap::new();
    let mut seen_watched = u64::MAX;
    let mut reply = vec![0; REPLY_MAX];
    let mut decoded: Vec<(usize, Reading)> = Vec::new();
    let mut batches: Vec<(u32, u64, usize)> = Vec::new();
    // The identity device's facts are read before the list is published, so the first list
    // Orion sees already carries them.
    let mut identity = match identity_device {
        Some((device, method)) => IdentityRead::open(client, &device, method)?,
        None => None,
    };
    let facts = match identity.as_mut() {
        Some(read) => read.read(client, &mut reply)?,
        None => None,
    };
    let initial_health = read_health(client)?;
    shared.with(|mirror| {
        mirror.set_devices(specs, facts);
        let summary = initial_health.unwrap_or_else(|| mirror.summarize_health(true));
        mirror.set_health(summary);
    });
    shared.changed();
    backoff.reset();
    let mut next_health = Instant::now() + HEALTH_EVERY;
    while !shared.stopping() {
        if client.generation() != connection {
            return Err(Error::Disconnected);
        }
        let version = shared.watched_version();
        if version != seen_watched {
            seen_watched = version;
            sync_subscriptions(
                client,
                shared,
                period,
                samples_period,
                &planned,
                &mut active,
                &mut routes,
            )?;
        }
        let mut had_events = false;
        while let Some(event) = client.next_event() {
            if event.state == DeviceState::Running && undescribed.contains(&event.device) {
                return Ok(Ended::Undescribed);
            }
            shared.with(|mirror| apply_event(mirror, &event));
            had_events = true;
        }
        let now = Instant::now();
        if had_events {
            next_health = now;
            shared.changed();
        }
        if now >= next_health {
            next_health = now + HEALTH_EVERY;
            let current = read_health(client)?;
            let changed = shared.with(|mirror| {
                let summary = current.unwrap_or_else(|| mirror.summarize_health(true));
                mirror.set_health(summary)
            });
            if changed {
                shared.changed();
            }
        }
        if let Some(read) = identity.as_mut()
            && read.due(now)
        {
            let facts = read.read(client, &mut reply)?;
            shared.with(|mirror| mirror.set_identity(facts));
            shared.changed();
        }
        let Some(first) = client.next_value(&mut reply, WAIT)? else {
            continue;
        };
        decoded.clear();
        batches.clear();
        decode_value(first, &reply, &mut routes, &mut decoded, &mut batches);
        // Drain any already-queued values (e.g. a burst from simultaneous subscriptions) so the
        // mirror is locked and the publisher wakes once for the whole batch.
        for _ in 1..VALUE_BURST_MAX {
            let Some(next) = client.next_value(&mut reply, Duration::ZERO)? else {
                break;
            };
            decode_value(next, &reply, &mut routes, &mut decoded, &mut batches);
        }
        if !batches.is_empty() {
            let changed_any = shared.with(|mirror| {
                let mut changed = false;
                let mut iter = decoded.drain(..);
                for (device, stamp, count) in batches.drain(..) {
                    if mirror.set_readings(device, stamp, iter.by_ref().take(count)) {
                        changed = true;
                    }
                }
                changed
            });
            if changed_any {
                shared.changed();
            }
        }
    }
    Ok(Ended::Stopped)
}

/// Decodes one subscription reply into `decoded` and records its `(device, stamp, count)` in
/// `batches` so a burst of values can be committed under a single mirror lock.
fn decode_value(
    value: lemnos_client::ValueInfo,
    reply: &[u8],
    routes: &mut HashMap<u64, Route>,
    decoded: &mut Vec<(usize, Reading)>,
    batches: &mut Vec<(u32, u64, usize)>,
) {
    let Some(route) = routes.get_mut(&value.subscription) else {
        return;
    };
    let payload = &reply[..value.len];
    let start = decoded.len();
    for item in &mut route.items {
        let reading = if item.out_buffer {
            values::read_out(item.plain, payload)
        } else {
            item.reader.read(payload)
        };
        match reading {
            Ok(reading) => decoded.push((item.item, reading)),
            Err(error) => {
                if !item.reported {
                    item.reported = true;
                    log(&format!("a reply did not read: {error}"));
                }
            }
        }
    }
    let count = decoded.len() - start;
    if count > 0 {
        batches.push((route.device, value.stamp_ns, count));
    }
}

/// Brings `lemnosd` value subscriptions in step with `shared.watched()`: subscribes each planned
/// value item of a newly watched device, and unsubscribes all items of a device that no longer has
/// any Orion subscribers.
fn sync_subscriptions(
    client: &Client,
    shared: &Shared,
    period: Duration,
    samples_period: Duration,
    planned: &HashMap<u32, Vec<PlannedItem>>,
    active: &mut HashMap<u32, Vec<u64>>,
    routes: &mut HashMap<u64, Route>,
) -> Result<(), Error> {
    let watched = shared.watched();
    let drop_devices: Vec<u32> = active
        .keys()
        .copied()
        .filter(|device| !watched.contains(device))
        .collect();
    for device in drop_devices {
        if let Some(subs) = active.remove(&device) {
            for sub in subs {
                routes.remove(&sub);
                if let Err(error) = client.unsubscribe(sub)
                    && transient(&error)
                {
                    return Err(error);
                }
            }
        }
        shared.with(|mirror| mirror.clear_readings(device));
    }
    for device in watched {
        if active.contains_key(&device) {
            continue;
        }
        let Some(items) = planned.get(&device) else {
            continue;
        };
        let mut subs = Vec::new();
        for group in by_method(items) {
            let first = group[0];
            let every = period_for(&group, period, samples_period);
            match subscribe(
                client,
                &first.device_name,
                &first.tag,
                first.method_id,
                every,
            ) {
                Ok(subscription) => {
                    let items = group
                        .iter()
                        .map(|item| RouteItem {
                            item: item.item,
                            reader: CompiledReader::compile(
                                &item.shape,
                                item.field.as_deref(),
                                item.exponent,
                            ),
                            plain: item.plain,
                            out_buffer: item.out_buffer,
                            reported: false,
                        })
                        .collect();
                    routes.insert(
                        subscription,
                        Route {
                            device: first.device,
                            items,
                        },
                    );
                    subs.push(subscription);
                }
                Err(error) if transient(&error) => return Err(error),
                Err(error) => {
                    for item in &group {
                        log(&format!(
                            "{}: {} not subscribed: {error}",
                            item.device_name, item.item_name
                        ));
                    }
                }
            }
        }
        active.insert(device, subs);
    }
    Ok(())
}

/// A device's planned items, one group per method they read (by contract and method), in the order
/// each method first appears: each group is one subscription.
fn by_method(items: &[PlannedItem]) -> Vec<Vec<&PlannedItem>> {
    let mut groups: Vec<Vec<&PlannedItem>> = Vec::new();
    for item in items {
        match groups
            .iter_mut()
            .find(|group| group[0].tag == item.tag && group[0].method_id == item.method_id)
        {
            Some(group) => group.push(item),
            None => groups.push(vec![item]),
        }
    }
    groups
}

/// Every device lemnosd has, with the value items that can be published and their subscription
/// plans (subscribed lazily only while an Orion subscriber watches the device's `values` topic).
///
/// Only a failure to list the devices, or a lost connection, fails the whole discovery. Any
/// other error on one device or item leaves that item out and logs why, so one bad device does
/// not hold back the rest.
/// The indexes of devices that could not be described, or are not live (their driver does not run),
/// come back too: an event says when one starts running, which is when it is read again.
/// The identity device, when one is described, comes back with the name it is called and the
/// method number of its `facts`.
#[allow(clippy::type_complexity)]
fn discover(
    client: &Client,
) -> Result<
    (
        Vec<DeviceSpec>,
        HashMap<u32, Vec<PlannedItem>>,
        Vec<u32>,
        Option<(String, u16)>,
    ),
    Error,
> {
    let mut specs = Vec::new();
    let mut planned: HashMap<u32, Vec<PlannedItem>> = HashMap::new();
    let mut undescribed = Vec::new();
    let mut identity = None;
    for entry in client.list()? {
        let mut items = Vec::new();
        let mut unpublished = Vec::new();
        let mut controls = Vec::new();
        let mut device_planned = Vec::new();
        match describe(client, entry.index) {
            // Not live: lemnosd describes a device that does not run from its manifest alone, with
            // no items. It is asked again when it runs, as one that could not be described.
            Ok(description) if !description.live => undescribed.push(entry.index),
            Ok(description) => {
                controls = controls_of(&description);
                if identity.is_none() && entry.tags.iter().any(|t| t == hello::IDENTITY_TAG) {
                    identity = facts_method(&description).map(|id| (entry.name.clone(), id));
                }
                for item in description
                    .items
                    .iter()
                    .filter(|item| item.kind == ItemKind::Value)
                {
                    let (tag, method, plain) = match plan(&description, item) {
                        Ok(planned) => planned,
                        Err(reason) => {
                            log(&format!(
                                "{}: {} not published: {reason}",
                                entry.name, item.name
                            ));
                            unpublished.push((item.name.clone(), reason));
                            continue;
                        }
                    };
                    let item_index = items.len();
                    device_planned.push(PlannedItem {
                        device: entry.index,
                        device_name: entry.name.clone(),
                        item: item_index,
                        item_name: item.name.clone(),
                        tag: tag.to_owned(),
                        method_id: method.id,
                        shape: method.returns.clone(),
                        field: item.field.clone(),
                        exponent: item.exponent,
                        plain,
                        out_buffer: method.has_out_buffer,
                        samples: item.samples,
                    });
                    items.push(ItemSpec {
                        name: item.name.clone(),
                        unit: item.unit.clone(),
                        plain,
                    });
                }
            }
            Err(error) if transient(&error) => return Err(error),
            Err(error) => {
                log(&format!("{}: not described: {error}", entry.name));
                undescribed.push(entry.index);
            }
        }
        if !device_planned.is_empty() {
            planned.insert(entry.index, device_planned);
        }
        let status = status_of(&entry);
        specs.push(DeviceSpec {
            index: entry.index,
            name: entry.name,
            driver: entry.driver,
            tags: entry.tags,
            status,
            items,
            unpublished,
            controls,
        });
    }
    Ok((specs, planned, undescribed, identity))
}

/// A status change from lemnosd's event, into the mirror. The refusal is passed on as the wire
/// numbers it, a number this bridge does not name included.
fn apply_event(mirror: &mut Mirror, event: &Event) {
    mirror.set_status(
        event.device,
        event.state,
        event.health,
        &event.reason,
        event.refusal.code(),
    );
}

/// A device as lemnosd lists it, with its status: the state, health, reason and refusal it gives.
fn status_of(entry: &DeviceEntry) -> Status {
    Status {
        state: entry.state,
        health: entry.health,
        reason: entry.reason.clone(),
        refusal: entry.refusal.code(),
        pushes: String::new(),
    }
}

/// A device's description. lemnosd waits for a call or a tick in flight and does not answer
/// `BUSY` for it; a `BUSY` from an older daemon is a moment, not a failure, and is asked again
/// (see [`describe_when_free`]).
pub fn describe(client: &Client, device: u32) -> Result<DeviceDescription, Error> {
    describe_when_free(|| client.describe(device))
}

/// Asks for a description again while the device answers `BUSY`, for a bounded time. Any other
/// answer, or a `BUSY` that lasts, is returned as it is.
pub fn describe_when_free(
    mut ask: impl FnMut() -> Result<DeviceDescription, Error>,
) -> Result<DeviceDescription, Error> {
    let until = std::time::Instant::now() + BUSY_BOUND;
    loop {
        match ask() {
            Err(Error::Refused { status, .. })
                if status == lemnos_core::Status::BUSY && std::time::Instant::now() < until =>
            {
                std::thread::sleep(BUSY_WAIT);
            }
            answer => return answer,
        }
    }
}

/// The method number of the identity device's `facts`, from its description.
fn facts_method(description: &DeviceDescription) -> Option<u16> {
    let item = description
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Value && item.name == hello::FACTS_METHOD)?;
    method_of(description, item)
        .ok()
        .map(|(_, method)| method.id)
}

/// The contract tag and method that read a value item, and what it publishes as, when the
/// item can be published: a reader takes no arguments, starts no job, and either has no
/// out-buffer and replies with a number, a flag or an optional number, or has an out-buffer
/// with a `text` or `colour_array` reading (excluding `system.identity/1`, whose facts go on
/// `hello.*` and whose `machine_id` is local/operator call-only). Otherwise the reason it
/// cannot be, which the resource labels with the item.
fn plan<'a>(
    description: &'a DeviceDescription,
    item: &OwnedItem,
) -> Result<(&'a str, &'a OwnedMethod, Plain), String> {
    let Some(contract) = description.contracts.get(usize::from(item.contract)) else {
        return Err(format!("no contract {} in its description", item.contract));
    };
    let Some(method) = contract.methods.iter().find(|m| m.id == item.method) else {
        return Err(format!(
            "no method answers {}/{}",
            contract.tag, item.method
        ));
    };
    if !method.params.is_empty() || method.job {
        return Err("takes arguments, has an out-buffer or is a job: not a reader".to_owned());
    }
    if method.has_out_buffer {
        if contract.tag == hello::IDENTITY_TAG || item.field.is_some() {
            return Err("takes arguments, has an out-buffer or is a job: not a reader".to_owned());
        }
        let plain = match (&method.returns, item.reading) {
            (OwnedShape::Str, Some(lemnos_core::Reading::Text)) => Plain::Text,
            (OwnedShape::Bytes, Some(lemnos_core::Reading::ColourArray)) => Plain::Bytes,
            _ => {
                return Err(
                    "takes arguments, has an out-buffer or is a job: not a reader".to_owned(),
                );
            }
        };
        return Ok((contract.tag.as_str(), method, plain));
    }
    let Some(plain) = plain_of(&method.returns, item.field.as_deref()) else {
        return Err(
            "replies with no plain value (a number, a flag or an optional number)".to_owned(),
        );
    };
    Ok((contract.tag.as_str(), method, plain))
}

/// The items a caller drives: controls and actions, each with what it takes. An item whose
/// method the device does not have is left out.
fn controls_of(description: &DeviceDescription) -> Vec<ControlSpec> {
    description
        .items
        .iter()
        .filter(|item| item.kind != ItemKind::Value)
        .filter_map(|item| {
            let (_, method) = method_of(description, item).ok()?;
            let takes = method
                .params
                .iter()
                .map(|param| shape_name(&param.shape))
                .collect::<Vec<_>>()
                .join(" ");
            Some(ControlSpec {
                name: item.name.clone(),
                takes,
            })
        })
        .collect()
}

fn subscribe(
    client: &Client,
    device_name: &str,
    tag: &str,
    method_id: u16,
    period: Duration,
) -> Result<u64, Error> {
    let mut handle = client.open_tag(device_name, tag)?;
    // The reading is read every `period`, and with `only_changes` the service sends a value only
    // when its bytes differ from the last. Never "as fast as it can be read": that has the
    // service read every published reading of the board in a loop.
    let period_us = u64::try_from(period.as_micros()).unwrap_or(u64::MAX).max(1);
    let subscription = client.subscribe(&mut handle, method_id, period_us, true)?;
    Ok(subscription.id)
}

/// Errors that mean the connection is gone or busy, rather than the item being unusable.
const fn transient(error: &Error) -> bool {
    matches!(
        error,
        Error::Disconnected | Error::TimedOut | Error::Stale | Error::Full
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_wire::{OwnedContract, OwnedParam};
    use std::cell::Cell;

    /// A refusal number from an event reaches the mirror as the wire sent it. A number this bridge
    /// does not name (7 here, from a service after it) is kept, never read as none.
    #[test]
    fn an_event_passes_its_refusal_number_on_as_sent() {
        use lemnos_client::DeviceHealth;
        let mut mirror = Mirror::new();
        mirror.set_devices(
            vec![DeviceSpec {
                index: 3,
                name: "x".to_owned(),
                driver: "d".to_owned(),
                tags: Vec::new(),
                status: Status {
                    state: DeviceState::Running,
                    health: DeviceHealth::Ok,
                    reason: String::new(),
                    refusal: 0,
                    pushes: String::new(),
                },
                items: Vec::new(),
                unpublished: Vec::new(),
                controls: Vec::new(),
            }],
            None,
        );
        for refusal in [0, 1, 2, 7] {
            let event = Event {
                device: 3,
                state: DeviceState::BackingOff,
                health: DeviceHealth::Ok,
                reason: "bind failed".to_owned(),
                refusal: lemnos_client::Refusal::from_code(refusal),
            };
            apply_event(&mut mirror, &event);
            let (devices, _) = mirror.snapshot();
            assert_eq!(devices[0].1.status.refusal, refusal);
        }
    }

    fn method(id: u16, params: usize, returns: OwnedShape, out: bool) -> OwnedMethod {
        OwnedMethod {
            id,
            name: format!("m{id}"),
            params: (0..params)
                .map(|i| OwnedParam {
                    name: format!("p{i}"),
                    shape: OwnedShape::U32,
                })
                .collect(),
            returns,
            has_out_buffer: out,
            job: false,
            hash: 0,
            added: false,
            added_fields: Vec::new(),
        }
    }

    fn item(kind: ItemKind, name: &str, method: u16, field: Option<&str>) -> OwnedItem {
        OwnedItem {
            kind,
            name: name.to_owned(),
            unit: String::new(),
            unit_state: lemnos_core::UnitState::Dimensionless,
            exponent: 0,
            min: None,
            max: None,
            real_min: None,
            real_max: None,
            real_step: None,
            real_warn_low: None,
            real_warn_high: None,
            contract: 0,
            method,
            field: field.map(str::to_owned),
            reading: None,
            step: None,
            warn_low: None,
            warn_high: None,
            group: None,
            samples: false,
        }
    }

    fn description() -> DeviceDescription {
        DeviceDescription {
            contracts: vec![OwnedContract {
                tag: "example.thing/1".to_owned(),
                kind: "other".to_owned(),
                hash: 0,
                methods: vec![
                    method(1, 0, OwnedShape::U32, false),
                    method(2, 1, OwnedShape::U32, false),
                    method(3, 0, OwnedShape::U8, true),
                    method(4, 0, OwnedShape::Str, false),
                    method(
                        5,
                        0,
                        OwnedShape::Record(vec![("x".to_owned(), OwnedShape::F32)]),
                        false,
                    ),
                ],
            }],
            items: vec![
                item(ItemKind::Value, "count", 1, None),
                item(ItemKind::Control, "target", 2, None),
                item(ItemKind::Value, "dump", 3, None),
                item(ItemKind::Value, "label", 4, None),
                item(ItemKind::Value, "x", 5, Some("x")),
                item(ItemKind::Value, "whole", 5, None),
            ],
            ..DeviceDescription::default()
        }
    }

    #[test]
    fn only_plain_readers_are_planned_and_a_field_is_checked() {
        let description = description();
        let planned = |name: &str| {
            let item = description.items.iter().find(|i| i.name == name).unwrap();
            plan(&description, item)
                .ok()
                .map(|(tag, method, _)| (tag.to_owned(), method.id))
        };
        assert_eq!(planned("count"), Some(("example.thing/1".to_owned(), 1)));
        assert_eq!(planned("x"), Some(("example.thing/1".to_owned(), 5)));
        assert_eq!(
            planned("target"),
            None,
            "a method with an argument reads nothing"
        );
        assert_eq!(planned("dump"), None, "an out-buffer reply is raw bytes");
        assert_eq!(planned("label"), None, "a string is not a number or a flag");
        assert_eq!(
            planned("whole"),
            None,
            "a record with no field has no plain value"
        );
    }

    /// A value item whose method no contract method answers is not planned, and the reason says
    /// so. Fails before the change: the reason was the same "no plain value" for every refusal.
    #[test]
    fn a_value_item_no_method_answers_is_not_planned_and_says_why() {
        let mut description = description();
        description
            .items
            .push(item(ItemKind::Value, "gone", 9, None));
        let item = description.items.iter().find(|i| i.name == "gone").unwrap();
        assert_eq!(
            plan(&description, item).map(|(tag, method, _)| (tag.to_owned(), method.id)),
            Err("no method answers example.thing/1/9".to_owned())
        );
    }

    /// An optional number is planned as one, with its float kind. An optional flag is not.
    #[test]
    fn an_optional_number_is_planned_and_an_optional_flag_is_not() {
        let mut description = description();
        description.contracts[0].methods.push(method(
            6,
            0,
            OwnedShape::Option(Box::new(OwnedShape::F32)),
            false,
        ));
        description.contracts[0].methods.push(method(
            7,
            0,
            OwnedShape::Option(Box::new(OwnedShape::Bool)),
            false,
        ));
        description
            .items
            .push(item(ItemKind::Value, "maybe", 6, None));
        description
            .items
            .push(item(ItemKind::Value, "flag", 7, None));
        let plain = |name: &str| {
            let item = description.items.iter().find(|i| i.name == name).unwrap();
            plan(&description, item).map(|(_, _, plain)| plain)
        };
        assert_eq!(plain("maybe"), Ok(Plain::Optional { float: true }));
        assert!(plain("flag").is_err());
    }

    #[test]
    fn subscribable_text_and_colour_array_out_buffers_are_planned_except_identity() {
        let mut description = description();
        description.contracts[0]
            .methods
            .push(method(6, 0, OwnedShape::Str, true));
        description.contracts[0]
            .methods
            .push(method(7, 0, OwnedShape::Bytes, true));
        let mut text_item = item(ItemKind::Value, "layer", 6, None);
        text_item.reading = Some(lemnos_core::Reading::Text);
        let mut bytes_item = item(ItemKind::Value, "frame", 7, None);
        bytes_item.reading = Some(lemnos_core::Reading::ColourArray);
        description.items.push(text_item);
        description.items.push(bytes_item);

        let text = description
            .items
            .iter()
            .find(|i| i.name == "layer")
            .unwrap();
        let bytes = description
            .items
            .iter()
            .find(|i| i.name == "frame")
            .unwrap();
        assert_eq!(plan(&description, text).map(|(_, _, p)| p), Ok(Plain::Text));
        assert_eq!(
            plan(&description, bytes).map(|(_, _, p)| p),
            Ok(Plain::Bytes)
        );

        // system.identity/1 out-buffer methods (including machine_id) are never published on values.
        description.contracts[0].tag = hello::IDENTITY_TAG.to_owned();
        let text = description
            .items
            .iter()
            .find(|i| i.name == "layer")
            .unwrap();
        assert!(plan(&description, text).is_err());
    }

    #[test]
    fn controls_are_listed_with_what_they_take() {
        let controls = controls_of(&description());
        assert_eq!(
            controls,
            [ControlSpec {
                name: "target".to_owned(),
                takes: "u32".to_owned(),
            }]
        );
    }

    fn planned(item: usize, tag: &str, method_id: u16, samples: bool) -> PlannedItem {
        PlannedItem {
            device: 1,
            device_name: "d".to_owned(),
            item,
            item_name: format!("i{item}"),
            tag: tag.to_owned(),
            method_id,
            shape: OwnedShape::F32,
            field: None,
            exponent: 0,
            plain: Plain::Number { float: true },
            out_buffer: false,
            samples,
        }
    }

    /// The items that read one method are one subscription: the three axes of a vector come in one
    /// reply. A method of another contract with the same number is another subscription.
    #[test]
    fn the_items_of_one_method_are_one_subscription() {
        let items = [
            planned(0, "accelerometer", 1, true),
            planned(1, "accelerometer", 1, true),
            planned(2, "temperature", 1, false),
            planned(3, "accelerometer", 1, true),
            planned(4, "accelerometer", 2, false),
        ];
        let groups: Vec<Vec<usize>> = by_method(&items)
            .iter()
            .map(|group| group.iter().map(|item| item.item).collect())
            .collect();
        assert_eq!(groups, [vec![0, 1, 3], vec![2], vec![4]]);
    }

    /// A method whose items read samples is subscribed at `samples_period` ([`SAMPLES_PERIOD`] by
    /// default, for lemnosd to clamp to its read floor); any other at the bridge's period.
    #[test]
    fn a_method_of_samples_is_subscribed_below_any_floor_and_any_other_at_the_period() {
        let period = Duration::from_millis(250);
        let sampled = [planned(0, "a", 1, true), planned(1, "a", 1, true)];
        let polled = [planned(2, "t", 1, false)];
        assert_eq!(
            period_for(&sampled.iter().collect::<Vec<_>>(), period, SAMPLES_PERIOD),
            SAMPLES_PERIOD
        );
        assert_eq!(
            period_for(
                &sampled.iter().collect::<Vec<_>>(),
                period,
                Duration::from_millis(33)
            ),
            Duration::from_millis(33)
        );
        assert_eq!(
            period_for(&polled.iter().collect::<Vec<_>>(), period, SAMPLES_PERIOD),
            period
        );
        assert_eq!(
            period_for(
                &polled.iter().collect::<Vec<_>>(),
                period,
                Duration::from_millis(33)
            ),
            period
        );
        assert!(SAMPLES_PERIOD < Duration::from_millis(1));
    }

    #[test]
    fn only_a_refused_link_or_a_timeout_is_transient() {
        assert!(transient(&Error::Disconnected));
        assert!(transient(&Error::TimedOut));
        assert!(!transient(&Error::Refused {
            status: lemnos_core::Status::NOT_SUPPORTED,
            text: String::new(),
        }));
    }

    #[test]
    fn a_busy_description_is_asked_again_and_any_other_answer_is_not() {
        let busy = || Error::Refused {
            status: lemnos_core::Status::BUSY,
            text: "the device isn't running".to_owned(),
        };
        let asked = Cell::new(0);
        let answer = describe_when_free(|| {
            asked.set(asked.get() + 1);
            if asked.get() < 3 {
                Err(busy())
            } else {
                Ok(description())
            }
        });
        assert_eq!(answer, Ok(description()));
        assert_eq!(asked.get(), 3, "two BUSY answers, then the description");

        let asked = Cell::new(0);
        let answer = describe_when_free(|| {
            asked.set(asked.get() + 1);
            Err(Error::Refused {
                status: lemnos_core::Status::NO_DEVICE,
                text: String::new(),
            })
        });
        assert!(matches!(
            answer,
            Err(Error::Refused { status, .. }) if status == lemnos_core::Status::NO_DEVICE
        ));
        assert_eq!(
            asked.get(),
            1,
            "a refusal that is not BUSY is not asked again"
        );

        let asked = Cell::new(0);
        let started = std::time::Instant::now();
        let answer = describe_when_free(|| {
            asked.set(asked.get() + 1);
            Err(busy())
        });
        let took = started.elapsed();
        assert!(answer.is_err());
        assert!(asked.get() > 1, "a BUSY is asked again");
        assert!(
            took >= BUSY_BOUND && took < BUSY_BOUND * 10,
            "a BUSY that lasts is given up at the bound: {took:?}"
        );
    }
}
