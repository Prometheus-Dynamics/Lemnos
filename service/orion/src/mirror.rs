//! The service's view of the devices, and what has changed since Orion last heard.
//!
//! The source thread writes it; the publisher takes what is due. Nothing here knows what a
//! device is, or what Orion is: a device is its entry, its value items and its controls, and
//! a change is a device that came or went, a state, or a value.
//!
//! Each device has a slot: a number the mirror gives it when it first appears and never reuses.
//! A new device list is compared with the one held. A device that is still there, with the same
//! driver, tags, items and controls, keeps its slot, and only its state and values can change. A
//! device that is gone is removed; one that is new is added; one whose description changed is
//! removed and added again. Nothing else in the list moves, so the publisher can say each change
//! on its own.
//!
//! Changes are coalesced: a value that moves twice before a publish goes out once, with its
//! latest value and the stamp it was read at, and a value equal to the one held is not a change.
//! There is no rate.
//!
//! The board's identity facts (`hello.*`, see [`crate::hello`]) are held here too: the identity
//! device's facts as the source last read them, and `offers` from the devices that run. Their
//! document is rebuilt when either changes.

use lemnos_client::{DaemonHealth, DeviceHealth, DeviceState};

use crate::hello;
use crate::values::{Plain, Reading};

/// What a device carries, as the source reads it from lemnosd.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceSpec {
    /// lemnosd's index for the device, which its events name.
    pub index: u32,
    pub name: String,
    pub driver: String,
    pub tags: Vec<String>,
    pub status: Status,
    /// The value items published for it, in order.
    pub items: Vec<ItemSpec>,
    /// Its value items the bridge cannot publish, by name, with the reason. Each is labelled on
    /// the device's resource and declared in no topic.
    pub unpublished: Vec<(String, String)>,
    /// Its control and action items, which Orion's `set` action drives.
    pub controls: Vec<ControlSpec>,
}

/// A value item, as published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSpec {
    pub name: String,
    pub unit: String,
    pub plain: Plain,
}

/// A control or action item: its name, and the shapes of the values it takes as a person
/// writes them (`u32`, `f32 f32`), empty for none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSpec {
    pub name: String,
    pub takes: String,
}

/// How a device stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: DeviceState,
    pub health: DeviceHealth,
    pub reason: String,
    /// Why the device waits, as the wire numbers it (`lemnos_wire::refusal`): 0 none, 1 absent, 2
    /// failed, and any other number as the service sent it.
    pub refusal: u8,
    /// Whether the bridge takes files pushed to the device, in words: empty for a device that
    /// takes none, `accepted`, or `refused: <why>` for one that takes files on a board that gave
    /// the bridge no place for them. The bridge's, not lemnosd's: see [`Mirror::set_pushes`].
    pub pushes: String,
}

/// The devices with their slots, and the facts, as [`Mirror::snapshot`] gives them.
pub type Snapshot = (Vec<(u64, DeviceSpec)>, Vec<(String, String)>);

/// What is due to go to Orion. Kept and reused by the publisher, so a steady flow of values
/// allocates nothing once its lists have grown.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Slots of devices that left, in the order they left.
    pub removed: Vec<u64>,
    /// Devices that came, with their slot and what they carry.
    pub added: Vec<(u64, DeviceSpec)>,
    /// Slots whose status moved, with the status now.
    pub status: Vec<(u64, Status)>,
    /// `(slot, item, value, stamp)`: the item's index in the device's items, the value, and the
    /// time the driver read it (its `CLOCK_MONOTONIC` nanoseconds, passed on unchanged).
    pub readings: Vec<(u64, usize, Reading, u64)>,
    /// The board's facts now, when they changed: each `hello.<name>` and its value, in order.
    pub hello: Option<Vec<(String, String)>>,
    /// The device set's generation, when it changed (a device came or went).
    pub set: Option<u64>,
    /// The daemon's liveness and device health summary, when it changed.
    pub health: Option<DaemonHealth>,
    /// `(slot, generation)` of each device whose description changed, its generation now.
    pub described: Vec<(u64, u64)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.added.is_empty()
            && self.status.is_empty()
            && self.readings.is_empty()
            && self.hello.is_none()
            && self.set.is_none()
            && self.health.is_none()
            && self.described.is_empty()
    }

    fn clear(&mut self) {
        self.removed.clear();
        self.added.clear();
        self.status.clear();
        self.readings.clear();
        self.hello = None;
        self.set = None;
        self.health = None;
        self.described.clear();
    }
}

#[derive(Debug)]
struct Item {
    value: Option<Reading>,
    stamp: u64,
    dirty: bool,
}

#[derive(Debug)]
struct Device {
    slot: u64,
    spec: DeviceSpec,
    items: Vec<Item>,
    /// True when at least one entry in `items` has `dirty == true`.
    items_dirty: bool,
    status_dirty: bool,
    /// Counts each change of what the device's description says (its state and reason, which
    /// `describe` carries). Starts at 1 when the device comes.
    generation: u64,
    generation_dirty: bool,
    /// True while this device's index in `Mirror::devices` is queued in `Mirror::dirty_devices`.
    in_dirty: bool,
}

#[derive(Debug, Default)]
pub struct Mirror {
    /// The next slot to give. Slots are never reused.
    next_slot: u64,
    devices: Vec<Device>,
    /// Direct lookup from lemnosd's `DeviceSpec::index` (when `< 4096`) to its position in
    /// `devices`, rebuilt on `set_devices`. Avoids an O(N) linear scan on every reading update.
    by_index: Vec<Option<usize>>,
    /// Positions in `devices` that have at least one pending change (`generation_dirty`,
    /// `status_dirty`, or `items_dirty`), so [`Mirror::take`] is O(dirty devices).
    dirty_devices: Vec<usize>,
    /// True when any change is pending for the next [`Mirror::take`].
    any_dirty: bool,
    /// Slots that left since the last take, and slots that came: announced by the next take.
    removed: Vec<u64>,
    added: Vec<u64>,
    /// The identity device's facts, as last read. `None` when it could not be read.
    identity: Option<Vec<(String, String)>>,
    /// The `hello.*` facts now, as [`hello::document`] leaves them.
    hello: Vec<(String, String)>,
    hello_dirty: bool,
    /// Counts each change of the device set: a device that came or went.
    set_generation: u64,
    set_dirty: bool,
    /// The daemon's liveness and device health summary, as last read.
    health: DaemonHealth,
    health_dirty: bool,
    /// The caller lease, in whole seconds: published as `hello.lease.seconds`, and given in a
    /// description. Zero until the publisher sets it.
    lease_seconds: Option<u64>,
    /// How many callers' leases have ended (their connections dropped): `hello.leases.ended`.
    leases_ended: u64,
    /// What each device's `pushes` says, by name, as the files thread found it.
    pushes: Vec<(String, String)>,
}

/// Whether a change of status changes what `describe` says: its state or its reason. Health is
/// not in the description, so a change of health alone is not one.
fn described_moved(held: &Status, new: &Status) -> bool {
    held.state != new.state || held.reason != new.reason || held.refusal != new.refusal
}

/// Whether the items or controls `describe` shows for a device changed. A device that is not
/// running shows none of them, so when neither the held nor the new spec runs, a change in its
/// held items is not a change of what is described: the state change that took it off already
/// was one. A device that comes back with a new shape while it runs is a change.
fn shown_shape_moved(held: &DeviceSpec, new: &DeviceSpec) -> bool {
    (held.status.state == DeviceState::Running || new.status.state == DeviceState::Running)
        && (held.items != new.items || held.controls != new.controls)
}

/// Whether two specs describe the same device, apart from its index and its status: what its
/// resource, topics and actions are made from.
fn same_shape(held: &DeviceSpec, new: &DeviceSpec) -> bool {
    held.name == new.name
        && held.driver == new.driver
        && held.tags == new.tags
        && held.items == new.items
        && held.controls == new.controls
}

impl Mirror {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves lemnosd's device `index` to its position in `self.devices` in O(1) via `by_index`
    /// (falling back to a scan only for out-of-range indices).
    fn device_pos(&self, index: u32) -> Option<usize> {
        let idx = index as usize;
        if let Some(slot) = self.by_index.get(idx) {
            return *slot;
        }
        self.devices.iter().position(|d| d.spec.index == index)
    }

    /// Rebuilds the direct `index -> position` lookup table after `self.devices` changes.
    fn rebuild_index(&mut self) {
        const MAX_DIRECT_INDEX: usize = 4096;
        self.by_index.clear();
        let max_idx = self
            .devices
            .iter()
            .filter_map(|d| {
                usize::try_from(d.spec.index)
                    .ok()
                    .filter(|&i| i < MAX_DIRECT_INDEX)
            })
            .max();
        if let Some(max_idx) = max_idx {
            self.by_index.resize(max_idx + 1, None);
            for (pos, device) in self.devices.iter().enumerate() {
                if let Ok(idx) = usize::try_from(device.spec.index)
                    && let Some(slot) = self.by_index.get_mut(idx)
                    && slot.is_none()
                {
                    *slot = Some(pos);
                }
            }
        }
    }

    /// Marks the device at `pos` as having pending changes for the next [`Mirror::take`].
    #[inline]
    fn mark_device_dirty(&mut self, pos: usize) {
        let device = &mut self.devices[pos];
        if !device.in_dirty {
            device.in_dirty = true;
            self.dirty_devices.push(pos);
        }
        self.any_dirty = true;
    }

    /// Makes the device list `specs`, with the identity device's facts as read for it. Devices
    /// that are still there keep their slots; the others are removed or added.
    pub fn set_devices(&mut self, specs: Vec<DeviceSpec>, identity: Option<Vec<(String, String)>>) {
        let mut held = std::mem::take(&mut self.devices);
        let mut kept = Vec::with_capacity(specs.len());
        // Whether a device came into the set by name. A device with the same name and a new shape
        // is updated in its own slot and is not a change of the set (see the set generation).
        let mut came = false;
        for mut spec in specs {
            spec.status.pushes = self.pushes_of(&spec.name);
            let same = held
                .iter()
                .position(|d| d.spec.name == spec.name && same_shape(&d.spec, &spec));
            match same {
                Some(at) => {
                    let mut device = held.swap_remove(at);
                    if device.spec.status != spec.status {
                        device.status_dirty = true;
                    }
                    if described_moved(&device.spec.status, &spec.status) {
                        device.generation += 1;
                        device.generation_dirty = true;
                    }
                    device.spec.index = spec.index;
                    device.spec.status = spec.status;
                    kept.push(device);
                }
                None => {
                    let slot = self.next_slot;
                    self.next_slot += 1;
                    self.added.push(slot);
                    // The same device with another shape (its items, say, once it runs) is a new
                    // slot, but not a new device: its generation carries on, one step on, so a
                    // generation never goes back. It is not a change of the set either.
                    let (generation, generation_dirty) =
                        match held.iter().find(|d| d.spec.name == spec.name) {
                            Some(d) => {
                                let moved = described_moved(&d.spec.status, &spec.status)
                                    || shown_shape_moved(&d.spec, &spec);
                                (d.generation + u64::from(moved), moved)
                            }
                            None => {
                                came = true;
                                (1, true)
                            }
                        };
                    kept.push(Device {
                        slot,
                        generation,
                        generation_dirty,
                        items: spec
                            .items
                            .iter()
                            .map(|_| Item {
                                value: None,
                                stamp: 0,
                                dirty: false,
                            })
                            .collect(),
                        items_dirty: false,
                        spec,
                        status_dirty: true,
                        in_dirty: false,
                    });
                }
            }
        }
        // A device left the set when no device of its name is in the new list.
        let went = held
            .iter()
            .any(|d| !kept.iter().any(|k| k.spec.name == d.spec.name));
        self.removed.extend(held.iter().map(|d| d.slot));
        if came || went {
            self.set_generation += 1;
            self.set_dirty = true;
        }
        self.devices = kept;
        self.rebuild_index();
        self.dirty_devices.clear();
        for (pos, device) in self.devices.iter_mut().enumerate() {
            let dirty = device.generation_dirty || device.status_dirty || device.items_dirty;
            device.in_dirty = dirty;
            if dirty {
                self.dirty_devices.push(pos);
            }
        }
        self.identity = identity;
        self.rebuild_hello();
        self.any_dirty = true;
    }

    /// What the device named `name` says of pushes now: empty until the files thread says.
    fn pushes_of(&self, name: &str) -> String {
        self.pushes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    }

    /// Whether the bridge takes files pushed to `name`, in words (see [`Status::pushes`]). Kept for
    /// a device that comes later, and its status is due again when the words change.
    pub fn set_pushes(&mut self, name: &str, text: &str) {
        match self.pushes.iter_mut().find(|(n, _)| n == name) {
            Some((_, held)) if held == text => return,
            Some((_, held)) => text.clone_into(held),
            None => self.pushes.push((name.to_owned(), text.to_owned())),
        }
        for (pos, device) in self.devices.iter_mut().enumerate() {
            if device.spec.name == name {
                text.clone_into(&mut device.spec.status.pushes);
                device.status_dirty = true;
                if !device.in_dirty {
                    device.in_dirty = true;
                    self.dirty_devices.push(pos);
                }
                self.any_dirty = true;
            }
        }
    }

    /// What `name` says of pushes until the files thread says otherwise: set only when nothing
    /// has been said of it yet, so it never takes back what the files thread found.
    pub fn init_pushes(&mut self, name: &str, text: &str) {
        if !self.pushes.iter().any(|(n, _)| n == name) {
            self.set_pushes(name, text);
        }
    }

    /// The identity device's facts as the source has just read them, or `None` when it could not
    /// be read: then none of its facts is published.
    pub fn set_identity(&mut self, identity: Option<Vec<(String, String)>>) {
        if self.identity != identity {
            self.identity = identity;
            self.rebuild_hello();
        }
    }

    /// The devices now, with their slots, and the facts to publish. The changes so far are the
    /// ones this list already holds, so they are dropped: a session published from this list
    /// starts from it.
    pub fn snapshot(&mut self) -> Snapshot {
        self.removed.clear();
        self.added.clear();
        self.health_dirty = false;
        // A session starts with the device set's generation (it is given to `Session::open`), and
        // with each device's generation published once: the next take carries them all.
        for (pos, device) in self.devices.iter_mut().enumerate() {
            device.generation_dirty = true;
            if !device.in_dirty {
                device.in_dirty = true;
                self.dirty_devices.push(pos);
            }
        }
        if !self.devices.is_empty() {
            self.any_dirty = true;
        }
        (
            self.devices
                .iter()
                .map(|d| (d.slot, d.spec.clone()))
                .collect(),
            self.hello.clone(),
        )
    }

    /// Rebuilds the `hello.*` document from the identity device's facts and the running devices'
    /// contract ids. Marks it due when it has changed.
    fn rebuild_hello(&mut self) {
        let offers = hello::offers(
            self.devices
                .iter()
                .filter(|d| d.spec.status.state == DeviceState::Running)
                .flat_map(|d| d.spec.tags.iter().map(String::as_str)),
        );
        // With the lease off the bridge says nothing about one: neither fact is in the document.
        let bridge: Vec<(&str, String)> = self.lease_seconds.map_or_else(Vec::new, |seconds| {
            vec![
                ("lease.seconds", seconds.to_string()),
                ("leases.ended", self.leases_ended.to_string()),
            ]
        });
        let document = hello::document_with(self.identity.as_deref(), &offers, &bridge);
        if document != self.hello {
            self.hello = document;
            self.hello_dirty = true;
            self.any_dirty = true;
        }
    }

    /// Sets the caller lease, in whole seconds (`None`: off), and says it in the hello document.
    pub fn set_lease(&mut self, seconds: Option<u64>) {
        self.lease_seconds = seconds;
        self.rebuild_hello();
    }

    /// The caller lease, in whole seconds; `None` when it is off.
    pub fn lease_seconds(&self) -> Option<u64> {
        self.lease_seconds
    }

    /// Counts one caller's lease ending, and says the new count in the hello document.
    pub fn note_lease_end(&mut self) {
        self.leases_ended += 1;
        self.rebuild_hello();
    }

    /// How many callers' leases have ended.
    pub fn leases_ended(&self) -> u64 {
        self.leases_ended
    }

    /// A device's state, by lemnosd's index. An unknown index is ignored, and so is a state
    /// that is the one held.
    pub fn set_status(
        &mut self,
        index: u32,
        state: DeviceState,
        health: DeviceHealth,
        reason: &str,
        refusal: u8,
    ) {
        let Some(pos) = self.device_pos(index) else {
            return;
        };
        let device = &mut self.devices[pos];
        let status = &mut device.spec.status;
        if status.state == state
            && status.health == health
            && status.reason == reason
            && status.refusal == refusal
        {
            return;
        }
        let moved = status.state != state;
        if moved || status.reason != reason || status.refusal != refusal {
            device.generation += 1;
            device.generation_dirty = true;
        }
        status.state = state;
        status.health = health;
        reason.clone_into(&mut status.reason);
        status.refusal = refusal;
        device.status_dirty = true;
        self.mark_device_dirty(pos);
        // Only a running device offers its contracts, so a change of state can change offers.
        if moved {
            self.rebuild_hello();
        }
    }

    /// A value read at `stamp` for item `item` of the device with lemnosd's index `index`. A
    /// value equal to the held one is not a change. Returns `true` when the held reading changed.
    pub fn set_reading(&mut self, index: u32, item: usize, reading: Reading, stamp: u64) -> bool {
        let Some(pos) = self.device_pos(index) else {
            return false;
        };
        let device = &mut self.devices[pos];
        let Some(slot) = device.items.get_mut(item) else {
            return false;
        };
        if slot.value.as_ref() != Some(&reading) {
            slot.value = Some(reading);
            slot.stamp = stamp;
            slot.dirty = true;
            device.items_dirty = true;
            self.mark_device_dirty(pos);
            return true;
        }
        false
    }

    /// Applies a batch of `(item, reading)` values read at `stamp` for one device in a single
    /// device lookup. Returns `true` when at least one item's held reading changed.
    pub fn set_readings(
        &mut self,
        index: u32,
        stamp: u64,
        readings: impl IntoIterator<Item = (usize, Reading)>,
    ) -> bool {
        let Some(pos) = self.device_pos(index) else {
            return false;
        };
        let device = &mut self.devices[pos];
        let mut changed = false;
        for (item, reading) in readings {
            let Some(slot) = device.items.get_mut(item) else {
                continue;
            };
            if slot.value.as_ref() != Some(&reading) {
                slot.value = Some(reading);
                slot.stamp = stamp;
                slot.dirty = true;
                changed = true;
            }
        }
        if changed {
            device.items_dirty = true;
            self.mark_device_dirty(pos);
        }
        changed
    }

    /// Drops cached readings for `index` when its Orion `values` topic has no subscribers, so a
    /// future subscriber receives a fresh reading even if the value equals what it was before.
    pub fn clear_readings(&mut self, index: u32) {
        let Some(pos) = self.device_pos(index) else {
            return;
        };
        let device = &mut self.devices[pos];
        for item in &mut device.items {
            item.value = None;
            item.dirty = false;
        }
        device.items_dirty = false;
    }

    /// Everything the mirror holds is due again: a new Orion session has none of it.
    pub fn mark_all(&mut self) {
        for (pos, device) in self.devices.iter_mut().enumerate() {
            device.status_dirty = true;
            let mut any_item = false;
            for item in &mut device.items {
                item.dirty = item.value.is_some();
                any_item |= item.dirty;
            }
            device.items_dirty = any_item;
            if !device.in_dirty {
                device.in_dirty = true;
                self.dirty_devices.push(pos);
            }
        }
        if !self.devices.is_empty() {
            self.any_dirty = true;
        }
    }

    /// Takes what is due into `into`, which is cleared first, and clears it here.
    pub fn take(&mut self, into: &mut Changes) {
        into.clear();
        if !self.any_dirty {
            return;
        }
        self.any_dirty = false;
        into.removed.append(&mut self.removed);
        for slot in self.added.drain(..) {
            // A device that came and went before this take is not announced at all: its removal
            // is what the publisher is told, and it has nothing to undo.
            if let Some(device) = self.devices.iter().find(|d| d.slot == slot) {
                into.added.push((slot, device.spec.clone()));
            }
        }
        if std::mem::take(&mut self.hello_dirty) {
            into.hello = Some(self.hello.clone());
        }
        if std::mem::take(&mut self.set_dirty) {
            into.set = Some(self.set_generation);
        }
        if std::mem::take(&mut self.health_dirty) {
            into.health = Some(self.health);
        }
        if self.dirty_devices.len() > 1 {
            self.dirty_devices.sort_unstable();
        }
        for pos in self.dirty_devices.drain(..) {
            let device = &mut self.devices[pos];
            device.in_dirty = false;
            if std::mem::take(&mut device.generation_dirty) {
                into.described.push((device.slot, device.generation));
            }
            if std::mem::take(&mut device.status_dirty) {
                into.status.push((device.slot, device.spec.status.clone()));
            }
            if std::mem::take(&mut device.items_dirty) {
                for (index, item) in device.items.iter_mut().enumerate() {
                    if std::mem::take(&mut item.dirty)
                        && let Some(value) = item.value.clone()
                    {
                        into.readings.push((device.slot, index, value, item.stamp));
                    }
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    /// The description generation of the device named `name`: the number its
    /// `lemnos.<device>.description` topic publishes, taken from the same field.
    pub fn description_generation(&self, name: &str) -> Option<u64> {
        self.devices
            .iter()
            .find(|d| d.spec.name == name)
            .map(|d| d.generation)
    }

    /// The device set's generation now: what a session starts from.
    pub fn set_generation(&self) -> u64 {
        self.set_generation
    }

    /// Updates the daemon's liveness and device health summary. Returns `true` when it changed.
    pub fn set_health(&mut self, health: DaemonHealth) -> bool {
        if self.health == health {
            return false;
        }
        self.health = health;
        self.health_dirty = true;
        self.any_dirty = true;
        true
    }

    /// The daemon's liveness and device health summary now: what a session starts from.
    pub fn health(&self) -> DaemonHealth {
        self.health
    }

    /// Summarizes the current devices into a [`DaemonHealth`] with `alive`, for a service that
    /// predates `DAEMON_HEALTH`.
    pub fn summarize_health(&self, alive: bool) -> DaemonHealth {
        let mut out = DaemonHealth {
            alive,
            total: u32::try_from(self.devices.len()).unwrap_or(u32::MAX),
            ..DaemonHealth::default()
        };
        for device in &self.devices {
            match device.spec.status.state {
                DeviceState::Running => {
                    out.running += 1;
                    match device.spec.status.health {
                        DeviceHealth::Ok => {}
                        DeviceHealth::Degraded => out.degraded += 1,
                        DeviceHealth::Failed => out.failed += 1,
                        DeviceHealth::Held => out.held += 1,
                    }
                }
                DeviceState::BackingOff => {
                    out.retrying += 1;
                    match device.spec.status.health {
                        DeviceHealth::Ok => {}
                        DeviceHealth::Degraded => out.degraded += 1,
                        DeviceHealth::Failed => out.failed += 1,
                        DeviceHealth::Held => out.held += 1,
                    }
                }
                DeviceState::Off => out.off += 1,
            }
        }
        out
    }
}

/// The state as `lemnos-ctl` names it.
pub const fn state_name(state: DeviceState) -> &'static str {
    match state {
        DeviceState::Running => "running",
        DeviceState::BackingOff => "retrying",
        DeviceState::Off => "off",
    }
}

/// The health as `lemnos-ctl` names it.
pub const fn health_name(health: DeviceHealth) -> &'static str {
    match health {
        DeviceHealth::Ok => "ok",
        DeviceHealth::Degraded => "degraded",
        DeviceHealth::Failed => "failed",
        DeviceHealth::Held => "held",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(index: u32, name: &str, items: &[&str]) -> DeviceSpec {
        DeviceSpec {
            index,
            name: name.to_owned(),
            driver: "fake-counter".to_owned(),
            tags: vec!["imu".to_owned()],
            status: running(),
            items: items
                .iter()
                .map(|name| ItemSpec {
                    name: (*name).to_owned(),
                    unit: String::new(),
                    plain: Plain::Number { float: true },
                })
                .collect(),
            unpublished: Vec::new(),
            controls: Vec::new(),
        }
    }

    fn take(mirror: &mut Mirror) -> Changes {
        let mut changes = Changes::default();
        mirror.take(&mut changes);
        changes
    }

    fn running() -> Status {
        Status {
            state: DeviceState::Running,
            health: DeviceHealth::Ok,
            reason: String::new(),
            refusal: 0,
            pushes: String::new(),
        }
    }

    fn fact(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn a_new_device_is_added_once_with_its_status_due() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        let first = take(&mut mirror);
        assert_eq!(
            first
                .added
                .iter()
                .map(|(slot, s)| (*slot, s.name.as_str()))
                .collect::<Vec<_>>(),
            [(0, "a"), (1, "b")]
        );
        assert_eq!(first.status, [(0, running()), (1, running())]);
        assert!(
            take(&mut mirror).is_empty(),
            "nothing changed, nothing goes out"
        );
    }

    #[test]
    fn a_device_that_stays_keeps_its_slot_and_nothing_else_moves() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        let _ = take(&mut mirror);
        // The list comes again with `a` gone: only `a` is removed, `b` keeps slot 1 and is not
        // described again, though its lemnosd index changed.
        mirror.set_devices(vec![spec(5, "b", &[])], None);
        let changes = take(&mut mirror);
        assert_eq!(changes.removed, [0]);
        assert!(changes.added.is_empty());
        assert!(changes.status.is_empty(), "b's status did not move");
        // A new device after that gets a slot never given before.
        mirror.set_devices(vec![spec(5, "b", &[]), spec(6, "c", &[])], None);
        let changes = take(&mut mirror);
        assert_eq!(changes.added.len(), 1);
        assert_eq!(changes.added[0].0, 2);
        assert!(changes.removed.is_empty());
    }

    #[test]
    fn a_device_that_comes_up_after_the_set_was_published_moves_its_slot_and_not_the_set() {
        // Not running at the first publication: no items. It comes up later, with items, while
        // the set is steady. The device keeps its name, so the set does not move; its slot does.
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "imu", &[])], None);
        let first = take(&mut mirror);
        assert_eq!(first.set, Some(1));
        let set = mirror.set_generation();
        mirror.set_devices(vec![spec(0, "imu", &["count"])], None);
        let changes = take(&mut mirror);
        assert_eq!(mirror.set_generation(), set, "the set did not change");
        assert!(changes.set.is_none(), "no set change goes out");
        assert_eq!(changes.removed, [0], "the old slot goes");
        assert_eq!(changes.added.len(), 1);
        assert_ne!(changes.added[0].0, 0, "the device has a new slot");
    }

    #[test]
    fn a_device_whose_description_changed_is_removed_and_added() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &["count"])], None);
        let _ = take(&mut mirror);
        mirror.set_devices(vec![spec(0, "a", &["count", "more"])], None);
        let changes = take(&mut mirror);
        assert_eq!(changes.removed, [0]);
        assert_eq!(changes.added.len(), 1);
        assert_eq!(changes.added[0].0, 1);
    }

    #[test]
    fn a_device_added_and_removed_before_a_take_is_not_announced() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        mirror.set_devices(Vec::new(), None);
        let changes = take(&mut mirror);
        assert_eq!(changes.removed, [0]);
        assert!(changes.added.is_empty());
    }

    #[test]
    fn a_value_goes_out_when_it_changes_with_the_stamp_it_was_read_at() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "thing", &["count"])], None);
        let _ = take(&mut mirror);
        assert!(mirror.set_reading(0, 0, Reading::Number(1.5), 42));
        assert_eq!(
            take(&mut mirror).readings,
            [(0, 0, Reading::Number(1.5), 42)]
        );
        assert!(!mirror.set_reading(0, 0, Reading::Number(1.5), 43));
        assert!(
            take(&mut mirror).is_empty(),
            "the same value is not a change"
        );
    }

    #[test]
    fn two_values_before_a_publish_go_out_as_the_latest_once() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "thing", &["ok"])], None);
        let _ = take(&mut mirror);
        mirror.set_reading(0, 0, Reading::Flag(true), 1);
        mirror.set_reading(0, 0, Reading::Flag(false), 2);
        assert_eq!(
            take(&mut mirror).readings,
            [(0, 0, Reading::Flag(false), 2)]
        );
    }

    /// What `describe` says carries the refusal, so a refusal that changes alone moves the generation.
    #[test]
    fn a_refusal_that_changes_alone_moves_the_description() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        take(&mut mirror);
        mirror.set_status(0, DeviceState::BackingOff, DeviceHealth::Ok, "bus", 1);
        assert_eq!(take(&mut mirror).described.len(), 1);
        mirror.set_status(0, DeviceState::BackingOff, DeviceHealth::Ok, "bus", 2);
        assert_eq!(take(&mut mirror).described.len(), 1);
        mirror.set_status(0, DeviceState::BackingOff, DeviceHealth::Ok, "bus", 2);
        assert!(
            take(&mut mirror).described.is_empty(),
            "the same refusal is no change"
        );
    }

    #[test]
    fn a_status_goes_out_when_any_part_of_it_moves() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(7, "thing", &[])], None);
        let _ = take(&mut mirror);
        mirror.set_status(7, DeviceState::Running, DeviceHealth::Ok, "", 0);
        assert!(
            take(&mut mirror).is_empty(),
            "the same status is not a change"
        );
        mirror.set_status(
            7,
            DeviceState::BackingOff,
            DeviceHealth::Failed,
            "read: timeout",
            0,
        );
        let moved = Status {
            state: DeviceState::BackingOff,
            health: DeviceHealth::Failed,
            reason: "read: timeout".to_owned(),
            refusal: 0,
            pushes: String::new(),
        };
        assert_eq!(take(&mut mirror).status, [(0, moved)]);
        mirror.set_status(
            7,
            DeviceState::BackingOff,
            DeviceHealth::Failed,
            "read: again",
            0,
        );
        assert_eq!(take(&mut mirror).status[0].1.reason, "read: again");
    }

    #[test]
    fn an_unknown_device_or_item_is_ignored() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "thing", &["count"])], None);
        let _ = take(&mut mirror);
        mirror.set_status(99, DeviceState::Off, DeviceHealth::Ok, "", 0);
        mirror.set_reading(5, 0, Reading::Number(1.0), 1);
        mirror.set_reading(0, 5, Reading::Number(1.0), 1);
        assert!(take(&mut mirror).is_empty());
    }

    #[test]
    fn mark_all_sends_everything_held_again() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "thing", &["count", "unread"])], None);
        let _ = take(&mut mirror);
        mirror.set_reading(0, 0, Reading::Number(2.0), 9);
        let _ = take(&mut mirror);
        mirror.mark_all();
        let changes = take(&mut mirror);
        assert_eq!(changes.status, [(0, running())]);
        assert_eq!(changes.readings, [(0, 0, Reading::Number(2.0), 9)]);
    }

    #[test]
    fn snapshot_is_the_list_held_and_drops_the_changes_it_already_has() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        let (devices, _) = mirror.snapshot();
        assert_eq!(devices.len(), 1);
        assert!(take(&mut mirror).added.is_empty());
    }

    #[test]
    fn the_device_set_generation_moves_once_per_change_of_the_set_and_not_when_steady() {
        let mut mirror = Mirror::new();
        assert_eq!(mirror.set_generation(), 0);
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        assert_eq!(mirror.set_generation(), 1, "two devices came in one change");
        assert_eq!(take(&mut mirror).set, Some(1));
        // The same list again: nothing moved.
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        assert_eq!(mirror.set_generation(), 1);
        assert!(take(&mut mirror).set.is_none());
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        assert_eq!(mirror.set_generation(), 2, "one left");
        assert_eq!(take(&mut mirror).set, Some(2));
    }

    #[test]
    fn a_devices_description_generation_moves_on_its_state_or_reason_and_not_its_health() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        let changes = take(&mut mirror);
        assert_eq!(
            changes.described,
            [(0, 1)],
            "a new device's first generation"
        );
        mirror.set_status(0, DeviceState::BackingOff, DeviceHealth::Ok, "bus", 0);
        assert_eq!(take(&mut mirror).described, [(0, 2)]);
        mirror.set_status(0, DeviceState::BackingOff, DeviceHealth::Ok, "bus gone", 0);
        assert_eq!(
            take(&mut mirror).described,
            [(0, 3)],
            "the reason is in the description"
        );
        mirror.set_status(
            0,
            DeviceState::BackingOff,
            DeviceHealth::Failed,
            "bus gone",
            0,
        );
        assert!(
            take(&mut mirror).described.is_empty(),
            "health is not in the description"
        );
        mirror.set_status(0, DeviceState::Running, DeviceHealth::Failed, "bus gone", 0);
        assert_eq!(take(&mut mirror).described, [(0, 4)]);
        // Steady: the same status again is not a change.
        mirror.set_status(0, DeviceState::Running, DeviceHealth::Failed, "bus gone", 0);
        assert!(take(&mut mirror).described.is_empty());
        // Off, and back: each is a change of state, so each moves the generation.
        mirror.set_status(0, DeviceState::Off, DeviceHealth::Failed, "off", 0);
        assert_eq!(take(&mut mirror).described, [(0, 5)], "off is a state");
        mirror.set_status(0, DeviceState::Off, DeviceHealth::Failed, "off", 0);
        assert!(take(&mut mirror).described.is_empty());
        mirror.set_status(
            0,
            DeviceState::BackingOff,
            DeviceHealth::Failed,
            "bus gone",
            0,
        );
        assert_eq!(take(&mut mirror).described, [(0, 6)], "retrying is a state");
    }

    /// What `describe` reads is the mirror's generation, and a generation the topic publishes is taken
    /// from the same mirror: so the mirror has the new generation before it is published, and is never
    /// older than a published one. Ordered by the calls, not by time.
    #[test]
    fn a_description_generation_is_never_older_than_one_published() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        assert_eq!(take(&mut mirror).described, [(0, 1)]);
        assert_eq!(mirror.description_generation("a"), Some(1));

        // The change is in the mirror as soon as it arrives: `describe` answers it before the topic
        // is published, and the publish that follows carries the same number.
        mirror.set_status(0, DeviceState::Off, DeviceHealth::Failed, "manual", 0);
        assert_eq!(mirror.description_generation("a"), Some(2));
        let published = take(&mut mirror).described;
        assert_eq!(published, [(0, 2)]);
        assert_eq!(mirror.description_generation("a"), Some(2));

        // Nothing published is ever ahead of what describe would answer.
        for (_, generation) in published {
            assert!(mirror.description_generation("a").unwrap() >= generation);
        }
    }

    /// Switching a device off is one change of its description, even when the list is taken again
    /// (a new session after a lost connection): the new list shows it off with no items, which is
    /// what the state change already said, so the generation does not move again.
    #[test]
    fn a_device_switched_off_and_listed_again_is_one_change() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &["x"])], None);
        take(&mut mirror);
        assert_eq!(mirror.description_generation("a"), Some(1));

        mirror.set_status(0, DeviceState::Off, DeviceHealth::Failed, "manual", 0);
        assert_eq!(
            mirror.description_generation("a"),
            Some(2),
            "off is one change"
        );
        take(&mut mirror);

        let mut listed = spec(0, "a", &[]);
        listed.status = Status {
            state: DeviceState::Off,
            health: DeviceHealth::Failed,
            reason: "manual".to_owned(),
            refusal: 0,
            pushes: String::new(),
        };
        mirror.set_devices(vec![listed], None);
        assert_eq!(
            mirror.description_generation("a"),
            Some(2),
            "listed again while off: the same description"
        );
        let changes = take(&mut mirror);
        assert!(changes.described.is_empty(), "{changes:?}");
    }

    #[test]
    fn a_device_whose_shape_changes_keeps_its_generation_counting_on() {
        let mut mirror = Mirror::new();
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        take(&mut mirror);
        assert_eq!(mirror.description_generation("a"), Some(1));

        // Running after being off gives the device items: a new shape, so a new slot. It is the
        // same device, so its generation goes on by one rather than starting again at one.
        mirror.set_devices(vec![spec(0, "a", &["x"])], None);
        assert_eq!(mirror.description_generation("a"), Some(2));
        let changes = take(&mut mirror);
        assert_eq!(changes.removed, [0], "the old slot is taken away");
        assert_eq!(
            changes
                .described
                .iter()
                .map(|(_, g)| *g)
                .collect::<Vec<_>>(),
            [2]
        );
    }

    #[test]
    fn offers_are_the_contracts_of_the_running_devices_and_change_with_them() {
        let mut mirror = Mirror::new();
        mirror.set_lease(Some(60));
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        let _ = take(&mut mirror);
        assert_eq!(
            mirror.snapshot().1,
            [
                fact("offers", "imu"),
                fact("lease.seconds", "60"),
                fact("leases.ended", "0")
            ]
        );
        mirror.set_status(0, DeviceState::Off, DeviceHealth::Ok, "", 0);
        assert!(take(&mut mirror).hello.is_none());
        mirror.set_status(1, DeviceState::Off, DeviceHealth::Ok, "", 0);
        assert_eq!(
            take(&mut mirror).hello,
            Some(vec![fact("lease.seconds", "60"), fact("leases.ended", "0")])
        );
        mirror.set_status(0, DeviceState::Running, DeviceHealth::Ok, "", 0);
        assert_eq!(
            take(&mut mirror).hello,
            Some(vec![
                fact("offers", "imu"),
                fact("lease.seconds", "60"),
                fact("leases.ended", "0")
            ])
        );
        mirror.set_status(0, DeviceState::Running, DeviceHealth::Failed, "read", 0);
        assert!(take(&mut mirror).hello.is_none());
    }

    #[test]
    fn pushes_start_not_ready_are_accepted_by_the_files_thread_and_go_back_when_it_loses_them() {
        use crate::pushes::{ACCEPTED, NOT_READY};
        let mut mirror = Mirror::new();
        // Said before the device is listed: its first status carries it.
        mirror.init_pushes("a", NOT_READY);
        mirror.set_devices(vec![spec(0, "a", &[])], None);
        let first = take(&mut mirror);
        assert_eq!(first.status.len(), 1);
        assert_eq!(first.status[0].1.pushes, NOT_READY);
        // The files thread has its sink.
        mirror.set_pushes("a", ACCEPTED);
        assert_eq!(take(&mut mirror).status[0].1.pushes, ACCEPTED);
        // A start that comes after never takes that back.
        mirror.init_pushes("a", NOT_READY);
        assert!(take(&mut mirror).status.is_empty());
        // Its session is lost: not ready again, at once.
        mirror.set_pushes("a", NOT_READY);
        assert_eq!(take(&mut mirror).status[0].1.pushes, NOT_READY);
        // A device the bridge takes no files for says nothing of pushes.
        mirror.set_devices(vec![spec(0, "a", &[]), spec(1, "b", &[])], None);
        let listed = take(&mut mirror);
        assert!(listed.status.iter().all(|(_, s)| s.pushes != ACCEPTED));
        assert!(listed.status.iter().any(|(_, s)| s.pushes.is_empty()));
    }

    #[test]
    fn the_identity_facts_come_with_offers_and_go_when_they_cannot_be_read() {
        let mut mirror = Mirror::new();
        mirror.set_lease(Some(60));
        mirror.set_devices(vec![spec(0, "a", &[])], Some(vec![fact("family", "alpha")]));
        let first = take(&mut mirror);
        assert_eq!(
            first.hello,
            Some(vec![
                fact("family", "alpha"),
                fact("offers", "imu"),
                fact("lease.seconds", "60"),
                fact("leases.ended", "0")
            ])
        );
        mirror.set_identity(Some(vec![fact("family", "alpha")]));
        assert!(take(&mut mirror).hello.is_none());
        mirror.set_identity(Some(vec![fact("family", "beta")]));
        assert_eq!(
            take(&mut mirror).hello,
            Some(vec![
                fact("family", "beta"),
                fact("offers", "imu"),
                fact("lease.seconds", "60"),
                fact("leases.ended", "0")
            ])
        );
        mirror.set_identity(None);
        assert_eq!(
            take(&mut mirror).hello,
            Some(vec![
                fact("offers", "imu"),
                fact("lease.seconds", "60"),
                fact("leases.ended", "0")
            ])
        );
    }

    #[test]
    fn set_readings_batches_changes_and_skips_unchanged() {
        let mut mirror = Mirror::new();
        mirror.set_devices(
            vec![
                spec(0, "imu", &["ax", "ay", "az"]),
                spec(1, "other", &["t"]),
            ],
            None,
        );
        let _ = take(&mut mirror);
        assert!(take(&mut mirror).is_empty());

        assert!(mirror.set_readings(
            0,
            100,
            [(0, Reading::Number(1.0)), (2, Reading::Number(3.0))]
        ));
        let first = take(&mut mirror);
        assert_eq!(
            first.readings,
            [
                (0, 0, Reading::Number(1.0), 100),
                (0, 2, Reading::Number(3.0), 100),
            ]
        );
        assert!(take(&mut mirror).is_empty());

        // Same values are skipped and leave mirror clean.
        assert!(!mirror.set_readings(
            0,
            200,
            [(0, Reading::Number(1.0)), (2, Reading::Number(3.0))]
        ));
        assert!(take(&mut mirror).is_empty());
    }
}
