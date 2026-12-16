# The client library and the C API

A program uses devices through the daemon's socket. There are three ways to speak to it: the Rust
client, the C API over that same client, or the [socket protocol](wire.md) itself, which needs
nothing from this repository.

The commands assume the daemon is running on the simulated board:

```sh
export LEMNOSD_SOCKET="${TMPDIR:-/tmp}/lemnosd.sock"
lemnosd --sim --board docs/examples/sim-board.toml &
```

## The Rust client

`lemnos-client` (`engine/client`) comes in three forms over one connection core:

| Type | Use it when |
|---|---|
| `Client` | Blocking calls. It can be shared between threads |
| `Session` | One thread owns it. `send_call` and `poll` never wait, for a loop that must not block |
| `AsyncClient` | The same calls as futures, with the `tokio` feature |

A whole program, `engine/client/examples/devices.rs`:

```rust file=engine/client/examples/devices.rs
//! Lists the devices a service has, then reads the first accelerometer through its contract.
//!
//! `cargo run -p lemnos-client --example devices -- SOCKET`

use std::io::Write;

use lemnos_client::Client;
use lemnos_contract_accelerometer::Accelerometer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let socket = std::env::args().nth(1).ok_or("usage: devices SOCKET")?;
    // The second argument is this program's name, as the service will know it.
    let client = Client::connect(&socket, "devices-example")?;
    let mut out = std::io::stdout().lock();

    for device in client.list()? {
        writeln!(
            out,
            "{} ({}): {:?}, {:?}, provides {}",
            device.name,
            device.driver,
            device.state,
            device.health,
            device.tags.join(" ")
        )?;
    }

    // An empty name means any device that provides the contract.
    let mut accelerometer = client.open::<dyn Accelerometer>("")?;
    let sample = accelerometer
        .read()
        .map_err(|status| format!("read refused: {status:?}"))?;
    writeln!(out, "x={} y={} z={} m/s²", sample.x, sample.y, sample.z)?;
    Ok(())
}
```

```sh
cargo run -q -p lemnos-client --example devices -- "$LEMNOSD_SOCKET"
```

What a client can do:

- **`list`, `find`**: the devices, and the first device with a tag. Each entry has the device's
  name, driver, tags, state, health, reason and `link`. `follow` walks the links. Health is
  `Ok`, `Degraded`, `Failed` or `Held`: stopped by its consumer's hold (a receiver whose consumer
  holds every buffer of its stream past the driver's bound), nothing of the device's own, and not
  a failure.
- **`last_stalls`**: each device's last stall (when it began and ended, and why), kept after the
  device recovers and its reason is cleared, so a stream's `Next::Stalled` can be explained after
  the fact ([streams](streams.md)). Only devices that stalled are listed; a service from before it
  lists none.
- **`open::<dyn Contract>(name)`**: a typed handle. Its methods are the contract's own. An empty
  name means any device that provides the contract. The contract traits are the crates in
  `contracts/`.
- **`open_tag`, `describe`, `call`**: the same without the contract's types, for a tool that learns
  a device from its description. Arguments and replies are bytes, encoded as the
  [protocol](wire.md) says.
- **`subscribe`, `next_value`**: the daemon reads a method at a period and sends each value.
  `subscribe` waits for the service's answer. On a timeout, or any failure other than a refusal, it
  cancels what it sent: a late answer is unsubscribed at once, so nothing is left live on the
  service and no value reaches the caller. A refusal is returned as `Refused`.
  `subscribe_pending(handle, method, period_us, only_changes)` returns the subscription's local id
  at once, without waiting for the service (on `Client`, `Session` and `AsyncClient`). The
  subscription stands: it is sent again after a reconnect, and it ends only by `unsubscribe` or by a
  refusal from the service. Its values come under the id (`ValueInfo::subscription`).
  `subscription_state(id)` says where it stands, as of what the service has said so far (a call or
  `next_value` reads what has arrived), as a `SubscriptionState` (`#[non_exhaustive]`):
  - `Pending`: asked for, not answered yet, or waiting for a connection;
  - `Live { period_us }`: the service is sending its values, at the period it granted;
  - `Refused(status)`: the service refused it. Reported once: the next read says `Unknown`;
  - `Unknown`: no such subscription (it never existed, it was unsubscribed, or its refusal was
    reported).

  `unsubscribe` takes the id of a live or a pending subscription. A pending one is forgotten
  locally, so it is not sent again; if the service answers it later, the client unsubscribes it at
  once. The client remembers up to 64 such cancelled requests, the oldest going first: past that, a
  late answer for the oldest stands on the service. The record is cleared when the connection ends,
  as the service answers nothing of a connection that ended. A refusal of a subscription that has
  worked before is retried on the backoff, not reported: only a subscription that never worked is
  refused for good. Refusals are remembered up to 64, the oldest going first.

  A subscription to a method with no arguments, or with an out buffer and a reading (a colour array,
  such as a light's `current`, or events, such as a raw device's `read_edges`), is served. No
  reading is read faster than the board's read floor: 10 ms unless the board file's `[host]`
  `read_floor_ms` sets it, and never under 1 ms. A subscriber that asks for less is granted the
  floor, and `Subscription::period_us` says what it was granted. A reading nobody subscribes to is
  not read at all. A colour array is granted no faster than 20 ms, whatever period is asked.
  A subscription is for a value that is looked at: a state, a temperature, a level. A consumer that
  needs every sample of a fast series takes it another way: a device's [stream](streams.md), or a
  call that hands over a batch (an inertial sensor's `read_batch` gives every sample its FIFO held,
  each with its time). Neither is held to the floor. Its values are the newest reading each time, so a slow subscriber gets the latest
  frame, and a method that changes often is never queued.

  Channel subsets are one method per subset: `next` subscribes a method at a period, with no
  `name`, `prefix.*` or `*` selection of channels, so a consumer that needs a subset subscribes
  each of its methods.
- **`set_power`**: off and on.
- **`start_job`, `wait_job`, `cancel_job`**: a long job. A typed handle's job method starts it and
  returns its number. `wait_job` passes each progress report to a closure and returns the job's
  status and result when it ends. Progress may skip steps: only the latest is kept. A `Session`
  starts one with `send_job` and sees `Incoming::JobStarted` and `Incoming::Job` from `poll`. A job
  open when the connection is lost ends as `INTERRUPTED`.
- **`usb_endpoints`, `usb_endpoints_release`**: a USB function's two bulk endpoints (`usb.function/1`), lent to this connection as `out` and `input` descriptors that the caller reads and writes itself. One connection holds them at a time; another gets `BUSY`. The caller passes the stream platform that takes descriptors off the socket (`lemnos-linux-stream`'s `LinuxStreams` on Linux), as for a stream. See [the wire's Endpoints section](wire.md#endpoints).
- **`usb_endpoints_end`**: the same, with a third descriptor, `end`, which reads EOF once the hold is over for good (the release, the holder going, the device switched off or reloaded, or the driver's endpoints ended). A service without the `ENDPOINTS_END` feature refuses it by name, `NOT_SUPPORTED`, and is never sent the request.
- **`open_stream`, `open_stream_writable`, `open_stream_unmapped`**: a device's [frame stream](streams.md). A stream whose shared ring header or marks page is of another layout is refused as `Error::Stream(RingError::Layout { which, found, expected })` (`lemnos_wire::ring::RingError`): `which` is `SharedLayout::Ring` or `SharedLayout::Marks`, and `found` and `expected` are the values in the memory and the one this build reads. It maps to the status `LAYOUT_MISMATCH` (C: `LEMNOS_E_LAYOUT_MISMATCH`, read with `lemnos_layout_refusal`). A frame read whose buffer was reused under it (the producer cut the stream's reader off) is `Error::StreamTorn { buffer }`, which maps to the status `TORN` (C: `LEMNOS_E_TORN`); the bytes are dropped, not returned. The stream says its buffer length (`buffer_len`) and count (`buffer_count`). `open_stream_unmapped` maps none of the buffers: frames, lengths (`plane_len`) and regions work, the bytes are not in this process ([Unmapped streams](streams.md#unmapped-streams)).
  `close_stream` gives it back. Dropping a `FrameStream` opened through a `Client` sends its close
  at once when the client is idle, and on the next wake while another call is waiting, without
  blocking the drop. A bare `Session`'s owner is its only writer, so it closes streams explicitly
  (or sends queued closes on its next call or `poll`). Closing the client gives up every stream it
  holds.
- **`open_stream_held(device, name, hold, platform)`**, and `open_stream_writable_held`: as
  `open_stream` (or `open_stream_writable`), and the consumer declares it holds at most `hold` of the
  stream's buffers at once. The host reserves that many for it and bounds
  its own holds by it; a declaration that does not fit is refused at attach, by name. The
  stream's buffer count, to size the declaration from, is in `describe(device)`'s
  `stream_layouts`, before any attach. It needs the
  service's `consumer-hold` part; an older service is refused by name, never sent the declaration. See
  [The consumer's declared hold](streams.md#the-consumers-declared-hold).
- **`packages`**: what became of the daemon's driver packages.
- **`board_id`**: the board the service serves, its board file's `[board] id`. A service from before the board-id feature (bit 7 of `features` in [the wire](wire.md)) does not say which board it is, so it refuses with `NOT_SUPPORTED`, and the client never reads the id from the service's name.
- **`next_event`**: a device's state, reason or health changed. Events come when the client asked
  for them in its Hello (the default). They are read off the socket inside any call and in
  `next_value`, and `next_event` only takes what has arrived by then. After a list, a client gets
  every later change of each device's state, reason or health, including a change of health with
  no change of state (about a quarter of a second after it), and a device that comes up after the
  list. An event may repeat a state the client has; the newest one is current. Up to 64 events
  queue. Past that the oldest go, so a client that stops reading should list the devices again.
  `Client::dropped_events()` counts those: the events the queue dropped, read or not, since the
  client was made. It never goes down. Clones share the count, and a reconnect does not reset it.
  It reads without waiting for a call in progress. The C API has no counter of its own.

### Device descriptions

`Client::describe(device)` returns a `DeviceDescription`. Besides its contracts and items it has
what a generic panel shows, with no code for the device:

- `label`, the board's name for the device (its id when the board names none);
- `kind`, the grouping its contracts give it (`sensor`, `power`, ...), `other` when none;
- `bus` (empty when none), `address` (`Option<u8>`, the 7-bit I2C address) and `location` (empty when
  the driver names none: a sysfs directory, a chip select, a port path, a UART name). When the
  driver names none, the host gives the board's own words for what the device uses, as `role name`
  (`line gpio7`, `pixels light`), joined by commas: the host knows them, the driver need not;
- `state` (`Option<u8>`: 0 running, 1 retrying, 2 off) and `reason`;
- `stream_layouts`: each stream the board declares for the device, with its `buffers` and
  `buffer_bytes` (`stream_layout(name)` finds one). It is the board file's, read when the service
  starts, and it is there whether or not anything is attached or allocated, and whether or not the
  device runs: a consumer sizes the hold it declares to `open_stream_held` from it, with one attach.
  Empty from a host from before it;
- `driven_by`: the devices that alone may drive this one, by id, when the board says
  `callers = "users"` on it. A call that changes the device from anyone else is refused
  `NOT_PERMITTED`, with words that name them; reads still answer. Empty when anyone may, and from
  a host from before it;
- for each item, `unit_state` (`UnitState`: known, dimensionless or unknown; an empty unit is unknown
  from a host that sends no state), `reading` (`Option<Reading>`), `step`, `warn_low`, `warn_high` and `group`, next to
  its `unit`, `exponent`, `min` and `max`, and `real_min`, `real_max` and `real_step` (`Option<f64>`:
  a float value's range, step and warning limits (`real_warn_low`, `real_warn_high`) in the unit,
  when the device gives them).

A value an older host does not describe reads as unknown (`None`, or empty text). `lemnos-ctl show`
prints exactly these, one panel per device.

### Versions at connect

The first frame each side sends carries the build's core hash and its Lemnos version, then the
hashes of its wire parts (see [`wire.md`](wire.md#core-and-parts)). A client that finds the
service's core hash different from its own refuses at once with `Error::LayoutMismatch`, whose text
is `core protocol differs`, with both hashes and the service's Lemnos version. A part that differs
is refused with `Error::PartMismatch`, which names the part. Both come in every form:
`Client::connect`, `Session::connect`, `AsyncClient::connect`, and the C API, which returns
`VERSION_MISMATCH` with the same text. Only the core and the parts are compared at connect. The
Lemnos version string is not: a client and a service from different revisions interoperate when
the interface they use is the same. Nothing else is checked for a refused connection.

Every typed open runs the bind check once, when it opens: `Client::open::<C>` on the blocking
client, `Session::open_typed::<C>` on a session, and `AsyncClient::open_typed::<C>` on the async
client. The rule, and the refusal texts, are under [The typed bind](#the-typed-bind). That read of
the description is the only extra cost of the check. Calls on the open handle, and every other path,
pay nothing for it: the steady-state calls allocate nothing, which `engine/client/tests/alloc.rs`
measures.

### The typed bind

A typed client was built with a contract `C`: its tag, its base hash and each of its methods, base
and added. Before it calls anything, the bind check compares them with the device's description, in
this order:

1. the device provides the contract's tag (else `ContractMissing`: the device does not provide it,
   and the open fails);
2. the device's base hash for the contract equals the client's base hash (else
   `ContractMismatch`, which names the contract and both hashes: a base method is laid out
   differently, and the open fails);
3. for each method the client has, the device has a method with the same number and name and the
   same method hash, and every added field the client's method uses, by the field's hash. A method
   that is not so is **refused at its call**, with the refusal below, and nothing is sent; the open
   goes ahead, and every other method is called as usual. So a new client works with an older
   daemon for everything both have, and fails only where it uses what the older daemon lacks.

Extra methods and fields on the device are ignored, so a new driver serves an old client. The open
handle lists what it refused (`Handle::refused`, and `RemoteCaller::refused` behind a typed
client's `caller`); a generated client's call of one of them answers its status (`NOT_SUPPORTED` or
`VERSION_MISMATCH`), and a session's call the named error. The texts, for contract
`camera.sensor/1`, method 12 `identity`:

- ``contract camera.sensor/1: this client needs method 12 `identity`; the device's driver does not provide it``
  (`MethodMissing`, `NOT_SUPPORTED`);
- ``contract camera.sensor/1: this client needs method 12 `identity`; the device's driver has another shape``
  (`MethodShape`, `VERSION_MISMATCH`);
- ``contract camera.sensor/1: this client needs field `embedded_data` of method 1 `info`; the device's driver does not provide it``
  (`FieldMissing`, `NOT_SUPPORTED`);
- ``contract camera.sensor/1: a base method is laid out differently (the device's base hash ..., this client's ...)``
  (`ContractMismatch`, `VERSION_MISMATCH`).

Nothing is called on a contract the check refuses, nor sent for a method it refused. The wire
carries no per-contract additions level:
the per-method check above gives the same guarantee, and says which method is missing.

### Typed opens and the C API

`lemnos_contract_hash` writes the base hash of the contract an open handle is for, as the device's
description has it, and its additions level (how many of its methods are additions). A C caller
compares the hash with the one its header was built with. The C API has no typed open: `lemnos_open`
takes a tag and checks nothing, so a C caller that needs the bind check compares the hash itself.

### Untyped tools

`lemnos-ctl` and the Orion bridge are untyped by design. They learn each device from its description
and call by method number and bytes, so they do not run the bind check and do not refuse a contract
at open: they are built without the contract traits and need not be built from the daemon's Lemnos
revision. A method the device's driver does not provide is refused by name, as `NOT_SUPPORTED`, the
same as for any caller.

The connection looks after itself. If the daemon restarts, the client reconnects, subscribes again
and finds its handles again by name and tag. A call made while the daemon is away fails with
`Disconnected`; the next one after it is back works. `Client::connecting` returns at once and
connects whenever the daemon appears. A connect the system refuses (no socket, or nothing listening
on it) fails with `Disconnected` as soon as it is refused: the session's backoff (100 ms, doubling to
8 s) spaces its own tries and is never added to a connect that has already failed, so a program
that reconnects on a delay of its own waits that delay and no more. The first try after a connection
ends is made at once, unless that connection stood less than a second: then it waits on the backoff
too, so a service that ends each connection it takes is not asked again without a pause.
`Client::generation()` goes up each time a connection ends, so a caller can tell what it kept per
connection is gone. Compare that, and do not poll `is_connected()` for it: a connection lost and made
again between two looks reads as connected at both. A frame stream is one such thing: it ends with the connection it was opened on, and is opened again on the
new one ([A daemon that dies](streams.md#a-daemon-that-dies)).

`Client::connect_within(path, name, bound)` is a first connect that waits. It tries on the same
backoff as `connecting` (100 ms, doubling, capped at 8 s), until the service answers or `bound` passes.
A service that is refused at once (a version or part mismatch) still fails at once. When the bound
passes first it fails with `TimedOut` (its text is "no answer in time"), at the bound, within the
time one sleep takes over it. A zero bound is `connect`: it makes one try and fails with
`Disconnected`.

A call's deadline (`set_timeout`, 5 s by default) bounds its writing as well as its answer: a
service that is alive but not reading, its side of the socket full, holds a write no longer than
the call's wait, and the call fails with `TimedOut` at its deadline. What was not written stays
queued for the connection and goes on a later turn; while too much is queued, a new request
fails with `Full`.

A call answers `BUSY` when the device's driver is in another call or a tick right then. The host
never waits on a driver, because a driver may be stuck. Ask again.

A call that times out does not say whether it applied: the service may still run it after the client
has given up, and the reply is lost. `Client::call_token(handle, method, args, reply, token)` makes
the same call with a `token` the caller chooses (any `u64`, unique to the caller's calls). The service
keeps the call's outcome under the connection's name and the token, so `Client::outcome(token)` can
answer after the timeout, after a reconnect, or from a new process of the same name. It answers
`Applied(status)` (the driver's method ran and returned `status`), `NotApplied(status)` (refused before
the driver's method ran), `Pending` (still running), or `Unknown` (never seen, aged out after ten
minutes, or evicted: the service keeps the last 256 calls). A service from before outcomes is called
without the token, and its outcome reads `Unknown`. `lemnos-ctl call` uses a token and, when the answer
does not come back, prints the outcome in its error.

Steady-state calls, values and frames allocate nothing in the client.

## The C API

`lemnos-capi` (`engine/capi`) is the same client behind `extern "C"` functions, declared in
`include/lemnos.h`. It builds as a static and a shared library. The header is the reference: every
function, struct and code is there with its rule.

| Function | What it does |
|---|---|
| `lemnos_version`, `lemnos_check_version` | The ABI handshake. Call `lemnos_check_version` first |
| `lemnos_client_open`, `lemnos_client_close` | Connect and disconnect |
| `lemnos_device_count`, `lemnos_device_info`, `lemnos_device_text` | The device list |
| `lemnos_board_id` | The board the service serves, its board file's `[board] id`, as text. Refused with `-EOPNOTSUPP` by a service that does not say |
| `lemnos_open` | Open a contract on a device, by tag |
| `lemnos_contract_hash` | The base hash and additions level of an opened contract, as the device describes it |
| `lemnos_call` | Call a method by number, with its arguments and reply as bytes |
| `lemnos_job_start`, `lemnos_job_cancel`, `lemnos_job_next` | Long jobs: start one, cancel it, and read its progress and its end |
| `lemnos_subscribe`, `lemnos_unsubscribe`, `lemnos_next_value` | Values at a period |
| `lemnos_set_power` | Off and on |
| `lemnos_item_count`, `lemnos_item_info`, `lemnos_item_text` | What a device says about itself |
| `lemnos_package_list`, `lemnos_package_info`, `lemnos_package_text` | What became of the daemon's driver packages |
| `lemnos_stream_open_held` | `lemnos_stream_open` for a consumer that declares its hold: `hold` buffers at once, with `LEMNOS_STREAM_WRITABLE` for a writer and no other flag. A declaration that does not fit is `LEMNOS_E_BUSY` with its reason; a service without the part is `LEMNOS_E_NOT_SUPPORTED` |
| `lemnos_stream_open`, `lemnos_stream_info`, `lemnos_stream_close` | Take a device's [frame stream](streams.md), read-only, `LEMNOS_STREAM_WRITABLE`, or `LEMNOS_STREAM_OPEN_UNMAPPED` (none of its buffers mapped), and give it back. Waits for the service's answer, up to the client's timeout. `lemnos_client_close` gives up every stream still open |
| `lemnos_stream_next_frame`, `lemnos_stream_release` | Take the next frame, read in place, and give its buffer back |
| `lemnos_stream_read`, `lemnos_stream_write`, `lemnos_stream_post_job` | Copy out of a buffer or into one, and post a job |
| `lemnos_stream_buffer_handle` | A new descriptor of a buffer's own dma-buf, to hand to a GPU or an encoder |
| `lemnos_stream_plane`, `lemnos_stream_plane_len`, `lemnos_stream_plane_handle` | On a stream whose buffers are in planes: a held frame's part in one plane, read in place; its length alone, which works on an unmapped stream; and a new descriptor of one plane's dma-buf |
| `lemnos_stream_region` | Where one plane of a buffer is: a new descriptor of its memory (a pool's memfd or a dma-buf), its offset, payload and allocated sizes, and whether the descriptor allows writes. Valid for the stream's life; see [Where a buffer's memory is](streams.md#where-a-buffers-memory-is) |
| `lemnos_stream_pool_page`, `lemnos_stream_generation` | A read-only descriptor of the pool page, for a second reader, and the pool's generation (a new one whenever the host makes a new pool) |
| `lemnos_stream_producer` | What the stream's producing device is doing: `LEMNOS_STREAM_PRODUCER_RUNNING` (0) or `_RETRYING` (1, with the failure's `CLOCK_MONOTONIC` nanoseconds), others passed through. The stream stays attached while it is retried. See [Producer state](streams.md#producer-state) |
| `lemnos_stream_end` | Why the stream ended, as `LEMNOS_STREAM_END_NONE` (0, running), `_CLOSED` (1), `_CONSUMER_FAULT` (2) or `_DEVICE_FAILED` (3); a code this build does not know comes back as its number, an end of unknown kind. `lemnos_stream_next_frame` returns 0 for a timeout and for an end: this tells them apart. See [Why a stream ended](streams.md#why-a-stream-ended) |
| `lemnos_stream_skipped` | How many frames the stream's reader was too late for, in total: lost frames are passed over by `lemnos_stream_next_frame`, which still returns the frame behind them. See [Waiting on the doorbell](streams.md#waiting-on-the-doorbell) |

Every call returns a status: 0 for success, a negative number for an error, and a positive count
where the call says so. Output structs start with their own size. Text comes back through a
callback or into a buffer the caller gives. A panic inside the library comes back as a status and
never unwinds into C.

A stream works as it does in the Rust client. The Rust wrapper's stream is closed when it is dropped; a C program closes its stream with `lemnos_stream_close`, or gives every stream up with
`lemnos_client_close`. `lemnos_stream_next_frame` gives the frame's bytes
in place, valid until the frame is released, and allocates nothing. On a stream of dma-bufs
(`LEMNOS_STREAM_BUFFER_HANDLES` in its info) each buffer has its own descriptor, and
`lemnos_stream_buffer_handle` gives the caller a new one to close when done. A stream of shared
memory has none and answers `-EOPNOTSUPP`. When the buffers are in planes (`planes` in the info is
above 1, from the board file's `planes`), each plane is a dma-buf of its own: a frame has no one
place in memory, so `lemnos_stream_next_frame` gives its data as `NULL`, `lemnos_stream_plane`
gives each plane's part, `lemnos_stream_plane_handle` each plane's descriptor, and
`lemnos_stream_read` and `lemnos_stream_write` address the planes end to end. On a stream opened with
`LEMNOS_STREAM_OPEN_UNMAPPED` (its info flags `LEMNOS_STREAM_UNMAPPED`) `*data` is `NULL`, `lemnos_stream_plane` gives a length of 0, and `lemnos_stream_read` and `lemnos_stream_write` answer `-EOPNOTSUPP`; `lemnos_stream_plane_len` and the regions still work. Calls on one stream wait for each other, never for the
client's other calls, so one thread can wait for frames while another calls methods. The C tests
(`engine/capi/tests/c_abi.rs`) call each of these through the same functions, against a service on the simulated board, and `engine/capi/tests/c/smoke.c` is the one C program: it includes `lemnos.h`, links the library and runs once, as `cargo test -p lemnos-capi` builds and runs it.

Install the headers, both libraries and their `pkg-config` files under a prefix:

```sh slow
scripts/install-capi.sh "$TMPDIR/lemnos"
```

The smoke program builds with `cc -std=c11 -Wall -Wextra -Werror -I include`, against the static library
(`liblemnos_capi.a`) or the shared one, and calls the surface the way a C caller does: the version, a client,
the device list and a device's text, a frame stream opened and closed, a stale handle, and the package list.
Link the static library, or the shared one, never both. A program that links the shared library finds it by
its SONAME, `liblemnos_capi.so.1`.

The interface has a version (`LEMNOS_ABI_MAJOR`, `LEMNOS_ABI_MINOR`) and a hash of its layouts. A
program built against a different major version or layout is refused by `lemnos_check_version`
before it can call anything else.

```sh
kill %1
wait
```
