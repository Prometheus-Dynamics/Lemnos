# The Lemnos socket protocol

Version 1. A client written in any language needs only this file. The test vectors at the end are
checked against the code by `engine/wire`, in both directions.

## Transport

A Unix domain stream socket. Both sides send at any time. A connection carries one byte stream each
way, and frames are not aligned to reads. All integers and floats are little-endian.

## Frames

```text
offset  size  field
0       4     length: the bytes after this field
4       2     kind
6       ...   the kind's fields, in order
```

The largest frame is 1 MiB, header included. A sender refuses to build a larger one. A receiver
closes the connection on a larger length, without reading it.

| Type | Encoding |
|---|---|
| `u8` to `u64`, `i8` to `i64`, `f32`, `f64` | fixed width |
| `bool` | one byte, 0 or 1. Anything else is malformed |
| `str`, `bytes` | a `u32` length, then the bytes. A `str` is valid UTF-8 |

## The kinds

| Kind | Name | Fields | Direction |
|---|---|---|---|
| 1 | Hello | core u64, lemnos name (32 bytes), version u16, name str, events bool, parts (tail) | to host |
| 2 | Welcome | core u64, lemnos name (32 bytes), version u16, features u64, host str, parts (tail) | to client |
| 3 | List | id u32 | to host |
| 4 | Device | id u32, device u32, name str, driver str, tags str, state u8, health u8, reason str, link str, jobs str, refusal u8, stall u8, stall_since u64, stall_ended u64, stall_reason str | to client |
| 5 | ListDone | id u32 | to client |
| 6 | Open | id u32, device str, tag str | to host |
| 7 | Opened | id u32, device u32, contract u8 | to client |
| 8 | Describe | id u32, device u32 | to host |
| 9 | Description | id u32, bytes | to client |
| 10 | Call | id u32, device u32, contract u8, method u16, reply_capacity u32, args bytes | to host |
| 11 | Reply | id u32, bytes | to client |
| 12 | Subscribe | id u32, device u32, contract u8, method u16, period_us u64, only_changes bool | to host |
| 13 | Subscribed | id u32, subscription u64, period_us u64 | to client |
| 14 | Unsubscribe | id u32, subscription u64 | to host |
| 15 | Value | subscription u64, stamp_ns u64, bytes | to client |
| 16 | SetPower | id u32, device u32, on bool | to host |
| 17 | StreamOpen | id u32, device u32, name str | to host |
| 18 | StreamRings | id u32, buffers u32, descriptors u8, buffer_bytes u32, frame_slots u32, job_slots u32, job_bytes u32, working Tail u32, kind Tail u32 | to client |
| 19 | Event | device u32, state u8, health u8, reason str, refusal u8 | to client |
| 20 | Refusal | id u32, status i32, text str | to client |
| 21 | StreamClose | id u32, device u32, name str | to host |
| 22 | StreamOpenHandles | id u32, device u32, name str | to host |
| 23 | StreamRingHandles | id u32, buffers u32, descriptors u8, buffer_bytes u32, frame_slots u32, job_slots u32, job_bytes u32, plane_bytes bytes, working Tail u32, kind Tail u32 | to client |
| 24 | Packages | id u32 | to host |
| 25 | Package | id u32, path str, driver str, reason str | to client |
| 26 | PackagesDone | id u32, mode u8, note str | to client |
| 27 | CallJob | id u32, device u32, contract u8, method u16, args bytes | to host |
| 28 | JobStarted | id u32, job u64 | to client |
| 29 | JobProgress | job u64, done u64, total u64 | to client |
| 30 | JobDone | job u64, status i32, bytes | to client |
| 31 | JobCancel | id u32, job u64 | to host |
| 32 | EndpointsOpen | id u32, device u32 | to host |
| 33 | Endpoints | id u32 | to client, with two descriptors |
| 34 | EndpointsClose | id u32, device u32 | to host |
| 35 | StreamTicket | id u32, device u32, name str, held u32, hold_ms u32, import bool | to host |
| 36 | StreamTicketRings | id u32, slot u32, buffers u32, buffer_bytes u32, frame_slots u32, job_slots u32, job_bytes u32, held u32, hold_ms u32, tail_bytes u32, rights u8, descriptors u8, plane_bytes bytes, with the reader's descriptors | to client |
| 37 | StreamUnticket | id u32, device u32, name str, slot u32 | to host |
| 38 | StreamTicketState | id u32, device u32, name str, slot u32 | to host |
| 39 | StreamTicketInfo | id u32, slot u32, live bool, reason u64, cut_at_ns u64, cuts u64 | to client |
| 40 | EndpointsOpenEnd | id u32, device u32 | to host |
| 42 | StreamOpenHeld | id u32, device u32, name str, hold u32, handles bool | to host |
| 41 | EndpointsEnd | id u32, with three descriptors | to client |
| 43 | CallToken | id u32, device u32, contract u8, method u16, reply_capacity u32, token u64, args bytes | to host |
| 44 | CallOutcome | id u32, token u64 | to host |
| 45 | OutcomeIs | id u32, state u8, status i32 | to client |
| 46 | StreamOpenBell | id u32, device u32, name str, hold u32, handles bool | to host |
| 47 | Health | id u32 | to host |
| 48 | HealthIs | id u32, alive bool, total u32, running u32, degraded u32, failed u32, retrying u32, off u32, held u32 (trailing) | to client |

`state`: 0 running, 1 backing off, 2 off. `health`: 0 ok, 1 degraded, 2 failed, 4 held (stopped by its consumer's hold, nothing of its own).
Held is in the core hash, so a peer built before it does not connect and is never sent a health it
can't read. 3 is not used: it is the package ABI's `GONE`, which the wire never carries, and held
is 4 in both, so `LEMNOS_HEALTH_HELD` is one number in both C headers. `status` is a
`lemnos-abi` status: 0 is success, a negative Linux errno is that errno, and lower codes are Lemnos's.
`tags` is comma-separated. An empty `device` in Open means any device with that tag.

`link` in Device is the name of another device this one is wired to, as the board file's `link`
says, or empty when it names none. The host carries it and never reads it: what the wiring means
is between the two devices' contracts. A camera sensor's `link` names its receiver and the
receiver's names its ISP, so a client follows a sensor to both through List alone. `link` was
appended to Device (rule 8): a host from before it sends Device without it, which reads as empty.

`refusal` in Device, and in Event, is why a device waits to retry: `0` none (running, or switched on), `1` absent (no such device here), `2` failed (present and not working). It is appended after `jobs`, so a host from before it sends none and a reader takes `0`; it moves no hash.

`stall`, `stall_since`, `stall_ended` and `stall_reason` in Device are the device's last stall: the last time its streams read their producer retrying, kept after the device recovers, since its `reason` is cleared then. `stall` is `0` none (never stalled), `1` standing, `2` ended. `stall_since` is when it began on the host's clock, the same number a stream that stalled for it reports as its producer's `since_ns`, so a reader matches the two exactly; a stall a linked device caused is that device's. `stall_ended` is when it ended (`0` unless it did), and `stall_reason` is why: the driver's failed health, or why the host waits to bind it again. A stall that stands keeps its start and its reason until it ends. The four are appended after `refusal`, so a host from before them sends none and a reader takes `0`, `0`, `0` and empty; they move no hash.

`CALL_OUTCOME` (256) in `features` says the service keeps the outcome of each call made with a token. It is not a part: it has no hash, and its three frames are `added` kinds of the core (43 to 45), so they move no hash either. A client sends CallToken and CallOutcome only to a host that set the bit, and a host without it refuses those kinds by name. `CallToken` is Call with a `token` the client chose, a `u64`, that the service keeps with the call's outcome under the client's Hello `name` (the first 32 bytes of it), so the outcome outlives the connection that made the call. `CallOutcome` asks about one token, and `OutcomeIs` answers with `state`: `0` unknown (never seen, aged out or evicted), `1` applied (the driver's method ran and returned `status`), `2` not applied (refused before the driver's method ran; `status` says why), `3` pending (started, not finished; `status` is 0). A call the host refused without dispatching (no device, a bad method, the lane never ran it) is `2`. A call whose driver is still running at the client's deadline is `3` until it finishes, and then `1`.

`DAEMON_HEALTH` (2048, bit 11) in `features` says the service answers `Health` (47) with `HealthIs` (48). It is not a part: it has no hash, and its two frames are `added` kinds of the core, so they move no hash either. A client sends `Health` only to a host that set the bit. `HealthIs` reports `alive` (whether the daemon's main loop finished a pass within 10 s and its control socket answered within 5 s), `total` (number of devices), state counts (`running`, `retrying`, `off`, summing to `total`), and unhealthy device counts (`degraded`, `failed`), then `held`, the devices held by their consumer (in neither; trailing, so 0 from a service before it).

`host` in Welcome is the service's name. When bit 7 (`BOARD_ID`, value 128) is set in `features`, it is instead the board file's `[board] id`, the board the service serves. Without the bit a client does not read a board id from `host` and reports `NOT_SUPPORTED` for it. The bit is not a part: it has no hash, and it adds no frame, so it moves no hash. It was added to version 1 after its first form, so a host from before it sends none, and a client from before it ignores it.

`jobs` in Device is the long jobs open on the device, from the host's job table (never from the
driver): `ID:DONE/TOTAL` each, the id in hex and the two counts decimal, joined by one space, at
most 64 of them (the host's limit on open jobs); empty when none is open. `DONE` and `TOTAL` are
the driver's last progress in the contract's unit, both 0 until it gives one. It was appended after
`link` (rule 8): a host from before it sends Device without it, which reads as no job, and a reader
from before it ignores the trailing text. The device's description carries the same list, appended
to its identity block.

`features` in Welcome is a set of bits, each saying the host can do one thing added to version 1
after its first form. A host leaves the bits it doesn't know clear, and a client ignores the bits
it doesn't know. A client uses what a bit stands for only when the host set it: an older host
closes the connection on a kind it doesn't know (rule 3).

| Bit | Value | The host |
|---|---|---|
| 0 | 1 | takes StreamOpenHandles, and may answer it with StreamRingHandles |
| 1 | 2 | takes Packages |
| 2 | 4 | takes CallJob and JobCancel |
| 4 | 16 | takes EndpointsOpen and EndpointsClose, and answers the first with Endpoints |
| 3 | 8 | frame streams are the shm rings of [`docs/ring.md`](ring.md), with the descriptors of this page's stream answers |
| 7 | 128 | the Welcome's `host` is the board file's `[board] id`, the board the service serves (see below) |

`contract` is the tag's position in the device's list, which Opened reports. `method` is the number
the contract declares. `args`, `bytes` and values mean something only to the contract. The host never
reads them, and no field names a kind of device.

`stamp_ns` in Value, like a frame's timestamp on a stream's ring, is nanoseconds on the host's
clock: `CLOCK_MONOTONIC` on Linux, the same clock as the kernel's `ktime_get_ns()`, so it compares
directly with a client's own `clock_gettime(CLOCK_MONOTONIC)`.

## The handshake

The first frame each side sends is Hello from the client and Welcome from the host. Both begin
with the same fixed-size prefix, 42 bytes, and nothing else:

```text
offset  size  field
6       8     core: the core hash of the sender's build (see below)
14      32    lemnos: the sender's Lemnos version, UTF-8, NUL-padded
46      2     version: the protocol version (1)
```

A reader checks `core` first, then reads `lemnos`, and compares nothing else until both have
been read. A `core` that is not its own is an error at once: the reader closes the connection,
whatever follows the prefix, and never decodes the rest. It can read the peer's Lemnos version
from the same prefix to say which revision it is. Only the prefix's place is fixed for every
version, so a later change to the rest of Hello or Welcome can't make this check misread a peer.

A host that refuses a Hello for its core still answers with its own Welcome, with the same
prefix, and then closes. So the client learns the host's core and Lemnos version and can name
both.

`lemnosd` also writes a warning for every client it refuses, so a client built against another
Lemnos that keeps retrying shows in the board's journal: the client's process id and name (read
from the socket's peer, since nothing past the prefix is read), both core hashes and both Lemnos
versions. A refusal for the protocol version or for malformed parts names the client by its Hello
name as well. A client served without some parts (their hashes differ) gets one warning that names
each part with both hashes.

## Core and parts

The wire is split into units, and each has its own hash. A client, a host and a driver package
need agree only on the units they use. A minor change to one unit does not refuse a peer that uses
another. Each hash is a 64-bit FNV-1a computed at compile time, not a number kept by hand, and each
is folded from one declaration: the frame table, the constants and the description's framing are
generated from the same tokens as the encoder and decoder, so a change to any of them moves the
hash.

- **The core** is the handshake, framing, the call and reply envelopes, devices, the event envelope,
  stream framing (StreamOpen, StreamReady, StreamClose), the description's framing, the stream ring's
  layout and the constants of all of these. Its hash is `CORE_HASH`, and Hello and Welcome carry it
  in the prefix. It is compared at once.
- **The parts** are the optional wire, each behind its feature bit in Welcome: stream handles
  (StreamOpenHandles and StreamHandles, with their limits), packages (Packages, Package and
  PackagesDone, with the package modes), jobs (CallJob, JobStarted, JobProgress, JobDone and
  JobCancel), shared rings (the shared-memory descriptors of a stream, [Streams](#streams)) and
  endpoints (EndpointsOpen and its answers, [Endpoints](#endpoints)), consumer-hold
  (StreamOpenHeld, [Streams](#streams)), frame-starts (the start records on the frame ring,
  [Frame starts](#frame-starts)) and job-bell (StreamOpenBell, [The job bell](#the-job-bell)). A
  part has its own hash,
  `PART_HASHES`. Hello and Welcome carry them in their tail, `parts`, as one record for each part the
  sender knows, keyed by the part's name (below). They are compared once the core agrees. A peer whose
  tail is empty has none to compare.

A **base** is the part of a unit both sides must agree on. Two things are left out of a base, and
so cannot move its hash: a frame kind marked `added` in the table, and a field whose type is `Tail`
(a trailing value, one a peer from before it does not send). A structure whose field is appended
therefore keeps its hash. The values this build computes are:

`core hash: 0xf80283e5b2e1835d`

`stream-handles part hash: 0x5b32fb2ec8dfa5ed`

`packages part hash: 0x818f26c404b4f968`

`jobs part hash: 0x353035866faf89f5`

`shared-rings part hash: 0x981c6833e8330a91`

`endpoints part hash: 0x0360342362a7f9d9`

`consumer-hold part hash: 0xcde074f06510cd51`

`frame-starts part hash: 0x2fa7a806ad3bef26`

`job-bell part hash: 0xd506c23f837b62d5`

Each contract has a base hash of its own, compared when a client opens it, not at Hello.
[Contract base hashes](contracts.md) lists them.

A part's feature bit is `1 << (number - 1)` for parts 1 to 6. Part 7, frame-starts, has bit
`1 << 9` (512): 64, 128 and 256 were already feature bits that are not parts (`ENDPOINTS_END`,
`BOARD_ID`, `CALL_OUTCOME`). Part 8, job-bell, has bit `1 << 10` (1024). The build refuses a part whose bit is not one bit, is another part's,
or is one of those.

The hashes do not include the Lemnos version string. Two builds with the same core interoperate
whatever their Lemnos versions. What a client sees when the cores differ: the connection is refused
at connect with `LayoutMismatch`, whose text is `core protocol differs`, with both core hashes and
the host's Lemnos version.

**Parts are negotiated by name.** Hello and Welcome carry one record for each part the peer knows:
its name length (one byte), its name, and its hash (eight bytes, little-endian). A part the peer
names that this build does not know is ignored. A part both builds know with the same hash is
agreed, and its feature bit is usable. A part both know with different hashes is refused by name:
the host clears that bit in Welcome, the client clears it from its own features, and calls that
need the part answer `PartMismatch`, whose text names the part and both hashes. Every other part
keeps working on the same connection. A part the peer does not list is neither agreed nor refused.
Malformed records close the connection. The C API returns `VERSION_MISMATCH` with the same text for
a refused part.

## Rules

Each of these closes a way the earlier protocol could go wrong.

1. **The version is checked.** The first frame is Hello. A host answers a different version with
   Refusal and closes. A client refuses a different version in Welcome. The core is checked
   before the version, then the parts: see The handshake.
2. **Every request gets an answer**, matched by `id`: its own reply or a Refusal. A Refusal's
   `text` for a Call or a CallJob the driver refused is the driver's own words for its cause when it
   gave any (`the slot has never booted good (force does not override this)`), and otherwise the
   host's sentence for the status. Two refusals with one status and different causes are told
   apart by their words; the status does not change. Unsubscribe,
   SetPower, StreamClose and JobCancel have no reply of their own and are answered with an empty Reply. Nothing is ignored in
   silence. `id` 0 is allowed and is not special.
3. **A malformed frame closes the connection** on either side, because the stream can no longer be
   trusted. That covers an impossible length, an unknown kind, a short field, a bad `bool` and bad
   UTF-8.
4. **Values are refused, never cut.** Something too large for a frame is an error to whoever tried
   to send it. No text is shortened.
5. **Nothing is unbounded.** A client that lets more than 4 MiB of answers queue up is closed. Value
   frames are dropped first when a client falls behind; replies never are.
6. **Closing ends everything.** Whatever a connection held ends when it closes, greeted or not:
   subscriptions, claims and streams.
7. **A repeated Hello changes nothing** and is answered with Welcome.
8. **Trailing bytes after the known fields are ignored.** This is how a field is appended
   compatibly: an older reader stops before it. A struct is a block (see Structs below), so the same
   holds inside one: its extra fields are skipped, and a field its writer did not send takes its
   default.
9. **The socket is mode 0660** after binding, whatever the umask.
10. **An addition is announced before it is used.** A kind added to version 1 is sent to a host
    only when its bit is set in Welcome's `features`, and to a client only in answer to a kind
    that says the client knows it. So neither side is ever sent a kind it would close on.

## Long jobs

Some methods start work that runs for a long time: an image written to storage, say. The contract
marks such a method as a job (the Description says which, below), and it is started with CallJob
in place of Call. CallJob is sent only to a host that set bit 2 of `features` (rule 10). A Call to
a job method gets Refusal with `NOT_SUPPORTED`, and a CallJob to any other method gets Refusal with
`INVALID_ARGUMENT`. A host refuses with `BUSY` while 64 jobs are open.

The answer is JobStarted, with the host's number for the job, or Refusal. From then on the host
sends this connection, and no other:

- JobProgress whenever the job has come further: `done` of `total`, in whatever unit the contract
  says (bytes, steps), `total` 0 while not known. Only the newest matters, and a host may drop one
  a client hasn't read yet, as it drops values (rule 5).
- JobDone, once, when the job is over. `status` 0 is success and `bytes` is then the result the
  contract defines, whole, in the form the contract declares for it (below). A failed job's `bytes`
  are never that result: they are words, UTF-8, saying why it failed, at most 256 bytes, or empty
  when nobody said. The driver gives them (a write that failed part-way names the byte it stopped
  at), and the host gives them for a job it ended itself (`the driver panicked`). The host passes on
  what the driver wrote only when it is UTF-8, cut at a character to 256 bytes, and drops it
  otherwise. A client shows them as the failure's cause and never decodes them as the contract's
  result. A cancelled job ends with `ECANCELED` (-125), and
  a job whose driver was lost (a panic, a rebind, the device switched off) with `EINTR` (-4).
  JobDone is never dropped.

**An out buffer's form.** An `#[out]` buffer declares its form the same way: `#[out(text)]` for
UTF-8 text, `#[out(bytes)]` for bytes, and a bare `#[out]` does not build. The description carries
the form as the method's result shape (`str` or `bytes`), which is in the method hash. Readers show
the reply in that form, as they show a job's result.

**A job's result form.** A job method declares its result's form in the contract:
`#[method(N, job, stall = SECS, result = text)]` for UTF-8 text, `result = bytes` for bytes. A job
method without one does not build. The description carries it as the method's result shape: `str`
for text and `bytes` for bytes, read whole like an out buffer, with no length before it. The JobId the
start answers with is implied by the job flag. Since the shape is in the method hash, the form is part
of what a client and a device agree on. A reader shows a text result as it is and a bytes result as
hex, whatever its bytes are; nothing is guessed from the bytes. A device from before this change
describes its job's result shape as `u64` (the JobId's); the Orion bridge refuses to start such a
job, by name, rather than guess its result.

A job that goes longer than its method's stall bound without a progress report ends with JobDone and
`ETIMEDOUT` (-110); its driver is told to stop it. The bound is declared in the contract (`docs/daemon.md`, "The stall bound
of each job method"). The bound is not part of any hash: a host with a different bound for a method is the same wire.

A packaged driver carries the bound in its package's method flags: `METHOD_JOB` (bit 0) and, from bit 8 up
(`METHOD_STALL_SHIFT`), the bound in seconds. This is a change to the package ABI, not to the wire: a package built
before it has no bound on its job methods, and the host refuses such a package by name: `job method N declares no stall bound: rebuild the package
with #[method(N, job, stall = SECS)]`. No contract hash moved: the bound is left out of `method_hash`, and the wire's hashes are unchanged.

JobProgress and JobDone for a job may come before its JobStarted, since the job runs on while the
answer is on its way: a client keeps them by job number until it knows the number.

JobCancel asks the driver to stop a job this connection started. It is answered with an empty
Reply, and the job's JobDone follows, with -125 or with how it really ended if it got there first.
A job another connection started is refused with `NOT_PERMITTED`, one that has finished or never
was with `NOT_FOUND`, and one an earlier run of the host started with `EINTR`: the high 32 bits of a
job number are different for each run of the host, so a number from before a restart is told from
one never given.

A job belongs to the connection that started it. When that connection closes, by any route, the
host cancels each of its jobs (rule 6). Nothing about a job survives the host: drivers keep no
state across a restart, so a client whose connection ended mid-job counts the job as interrupted.

## Driver packages

Packages asks what became of the driver packages the host was configured with. The host answers
with one Package for every file it looked at, in the order it looked, then PackagesDone. A Package
with a `driver` was loaded and that is its driver's name; one with an empty `driver` was refused
and `reason` says why, in words. `mode` in PackagesDone is 0 when no package directory is
configured, 1 when only signed packages run and 2 when any package runs. `note` is empty unless
the directory could not be used at all (signed mode with no keys, a directory that can't be read,
a host that can't load shared objects), and then says why. A host with packages off answers
PackagesDone alone.

A client sends Packages only to a host that set bit 1 of `features` (rule 10).

## Descriptors

**Declared break (descriptor layout).** The answers StreamRings and StreamRingHandles carry the
stream's shared-memory descriptors in the order of [`lemnos_wire::ring::fds`] (seven before the
buffers). The earlier answers, which carried three (or two plus buffers) with the older ring, are
gone: a host and a client built from different revisions cannot share a stream. What is additive:
the feature bit `SHARED_RINGS` (8), which is part 4 (`shared-rings`, whose hash folds the descriptor layout of [`ring::fds`](../engine/wire/src/ring.rs)): a client refuses to open a stream from a host that does not set it, and the shm layouts that the ring header and the marks page carry (`ring::layouts`). What is not: the
meaning of the descriptors of the answer kinds, which is why those kinds were renamed (the layout
hash moves with the names, so a mismatch is refused at the handshake rather than misread).

StreamRings says how many file descriptors arrive with it, as `SCM_RIGHTS` on the same `sendmsg`
that carries the frame's first byte: the seven of the stream's rings and pages, in the order
[`lemnos_wire::ring::fds`](../engine/wire/src/ring.rs) gives (the frame ring, the pool page, the job
ring, the job acks, the doorbell's eventfd and page, and the holds page), then the pool's buffers.
For a shared stream the buffers are one descriptor, so `descriptors` is 8. A client reads the
socket with `recvmsg` while a StreamOpen is outstanding, because a plain read discards
descriptors. Descriptors passed to the host are closed unread.

StreamRingHandles carries its descriptors the same way, in one message: the seven, then one descriptor
per plane of each buffer, buffer by buffer and each buffer's planes in order. `plane_bytes` is each
plane's length as a little-endian u32, at most 8 of them, adding up to `buffer_bytes`. It is empty
for a buffer of one plane, the usual case. `descriptors` is `7 + buffers × planes`, and
`buffers × planes` is at most 128, so at most 135 descriptors arrive. A client that sends
StreamOpenHandles gives its `recvmsg` room for 135 descriptors: what doesn't fit is lost, and the
stream with it. A client refuses a StreamRingHandles whose `buffers` is 0, whose `plane_bytes` isn't
whole lengths, more than 8 of them, a zero length, or a sum other than `buffer_bytes`, whose
`buffers × planes` is over 128, whose `descriptors` isn't `7 + buffers × planes`, or that came
with a different number of descriptors, and closes the connection, as for any frame that can't be
trusted.

## Streams

**Kernel uAPI (module streams), no socket hash moves.** The module's own frame streams (`LEMNOS_STREAM_*`
in `kernel/lemnos.h`) have one form now: the shm ring, with the job block after the pool page. The
`LEMNOS_RING_*` frame and return words are removed, `LEMNOS_STREAM_CREATE_SHM` is no longer a flag (a create
with it is `EINVAL`), and frame rings of fewer than two slots are refused. The job words are at the pool
page's control block: head `control + 2`, tail `control + 3`, slots from `control + 4`, where `control` is
the pool page's start plus 8, plus the buffer count, plus 64. The socket protocol is unchanged, so none of
the hashes below moves. The kernel uAPI has no hash of its own: its change is recorded here and in
[`kernel-module.md`](kernel-module.md#the-modules-own-streams).

StreamOpen takes one stream of one device for this connection. `name` is the stream's name under
that device in the board file (`[devices.streams.<name>]`). A stream has one consumer: a second
StreamOpen gets Refusal with `BUSY`; an unknown device or name gets `NOT_FOUND`. StreamClose gives
it up; a connection closing gives up every stream it held. After StreamRings nothing about a frame
crosses the socket.

| Descriptor | What it is |
|---|---|
| frame ring | a sealed memfd holding a `shm-ring` ring of two fields: field 0 the frames, field 1 the frame-starts records ([Frame starts](#frame-starts)). A host from before field 1 makes one field. Map it read-only, with `Reader::attach_from_start` |
| pool page | a sealed page of `shm-ring-buffers`: the buffers' tickets and the reader cut-offs. Read-only |
| job ring | a `shm-ring` ring the consumer writes, one field, a job per sample. Write end |
| job acks | a 64-byte page the host writes: word 0 is how many jobs it has collected; words 1 to 5 are the producer's state ([`streams.md`](streams.md#producer-state)). A reader that knows only word 0 ignores the rest. Read-only |
| doorbell eventfd | rung by the host after each frame. Waiting on it is optional |
| doorbell page | the consumer's own `shm-ring-doorbell` page, writable |
| holds page | the consumer's own `shm-ring-holds` page of marks, writable |
| buffers | the pool's buffers, one descriptor for shared memory, one per plane of each buffer for dma-bufs. Map read-only, or writable for a stream the consumer fills (below) |

The frame ring, the pool and the holds are the [shm family's](ring.md) layout, word for word; the
protocol does not restate it. Its end word says whether the stream closed (1), faulted (2) or ended because the device producing it failed (3). A value not listed is an end of unknown kind, not a running stream (an added value is not a layout change; [`streams.md`](streams.md#why-a-stream-ended)). Code 3 is declared outside the constants the core hash folds, so adding it moved no hash and a peer built before it still connects. The job-ack page also carries the producer's state (words 1 to 5, [`streams.md`](streams.md#producer-state)); its size is in no hash.

### Frame starts

Part 7, `frame-starts` (bit `FRAME_STARTS`, 512), says that the host may announce a frame at its
start, before the frame is published, so that a consumer can read the rows already written while
the rest are still arriving. The announcements are samples on **field 1** of the frame ring
(`ring::starts::FIELD`). The frames stay on field 0. A reader of field 0 (`BufferReader`) passes
the other field's samples over, and the ring's layout value stays the same (the field count is a
number in the ring's header). A host from before the part makes a ring with one field, and a
client from before it never reads field 1. The part has no frame. Its hash folds the record below
(`ring::starts`), so a host whose record differs is refused by name and its records are not read.

One record per sample, 24 bytes, little-endian. The sample's time is `start_ns`:

| Bytes | Field |
|---|---|
| 0 to 3 | `buffer`: the stream buffer the frame is being written into (a buffer number, not a pool index) |
| 4 to 7 | `state`: 1 started, 2 abandoned. A record with another state is skipped |
| 8 to 15 | `sequence`: the sequence the frame will be published with |
| 16 to 23 | `start_ns`: `CLOCK_MONOTONIC` nanoseconds of the frame's start, the timestamp the frame will carry |

The rules a consumer can rely on:

- **Started** comes before the frame entry with the same `buffer` and `sequence`. The host rings
  the doorbell for it. Until that frame is published, the buffer belongs to the producer: reading
  it (`FrameStream::read`) shows the frame as it is being written, and nothing holds it.
- A start ends in exactly one of these ways:
  - its frame is published with the same buffer and sequence. That frame can carry a failure
    reason with 0 bytes: a frame the block flagged as bad;
  - an **abandoned** record with the same buffer and sequence arrives: the frame will never be
    published (cut short, lost, the consumer went away, or the producer stopped or restarted);
  - as a backstop, a frame entry or a start with a higher sequence arrives, or the stream reports a
    stall or ends. Frames are published in rising sequence, so a lower sequence still pending will
    not be published.
- Not every frame gets a start. A start the producer could not see in time (two starts between its
  reads), a start with no buffer to write into, and every frame of a producer that doesn't announce
  starts come only as frames. A consumer treats a frame that had no start as a plain frame.
- Records the ring wrote over before they were read are counted and passed over
  (`StartReader::missed`). The backstop above ends any start whose end record was lost that way.
- Only a client whose Hello agreed to `frame-starts` is sent them. A stream opened by a client
  that did not agree gets no start records and no doorbell for a start, so it wakes once per
  frame, as before the part (`engine/host/tests/stream_starts_agreed.rs`).

On Linux the `rp1-csi2` receiver announces starts. It takes the buffer from the kernel module's
frame-start word (`LEMNOS_RP1_CSI2_IOC_FRAME_STARTS`, `start_buffer`; see
[`streams.md`](streams.md#frames-in-progress)). A driver package cannot announce starts: the
package interface has no call for it.

### The job bell

Part 8, `job-bell` (bit `JOB_BELL`, 1024), lets a consumer's job post wake the producer, so a
producer that serves jobs need not look at the job ring on a timer. A client that wants it opens the
stream with StreamOpenBell (StreamOpenHeld's fields; `hold` 0 declares nothing). The answer is
StreamRings or StreamRingHandles with two more descriptors at the end, counted in `descriptors`: the
job doorbell's eventfd, and its page, read-only. The client sends StreamOpenBell only to a host
whose Welcome set the bit; to any other it sends the frames it sent before, and gets no bell.

The job doorbell is an `shm-ring-doorbell` doorbell with the roles of the frame doorbell turned
round: the host is the subscriber, the consumer the publisher. Two words decide every wake:

- the page's word 0, `sleeps << 1 | asleep`, written only by the host;
- the job ring's head, written only by the consumer's ring writer.

Each side writes its own word, then a sequentially consistent fence, then reads the other's:

- **Host**, when the producer asks for a job and the ring is empty: store "asleep" for a new sleep
  (SeqCst), fence (SeqCst), read the job ring once more. A job found is returned and the page set
  awake. Every empty look is a new sleep, even when the page already says asleep: the ring for the
  sleep before may have been spent by a post whose job an earlier look took, and a host that stayed
  in that sleep would not be rung for the next post.
- **Consumer**, after a post (the head stored with Release): fence (SeqCst), read the page
  (Acquire). Asleep, and not yet rung for this sleep: one `write` to the eventfd.

The two fences are in one total order. If the host's is first, the consumer reads "asleep" and
rings. If the consumer's is first, the host's look finds the job and does not sleep. A post cannot
pass both. A ring wakes the host, which runs the producer's next tick; the producer drains the ring,
and finds it empty again before the host sleeps again: one wake per drain, however many posts. A
consumer that never rings (one without the part) is served as before, on the producer's own timer.
A producer asks `StreamEndpoint::jobs_wake` whether a job's arrival wakes it: true while its
consumer rings, and true while no consumer is attached, since nobody can post and the host makes
the producer's tick due the moment a consumer attaches. So a stream the board file declares and
nothing opens is not looked at. A driver loaded as a package reads it as `false` (the C ABI does
not carry it) and keeps its own schedule. The drivers that stop polling while it is true, each
with a backstop tick for a lost wake: `usb-gadget` (its data stream), `ov9782` (`values`), `pisp-fe` and `pisp-be` (`config`, with the module's completion doorbell on their own stream) and `coral-edgetpu` (`jobs`). The host takes each
ring on a thread of its own that makes the producer's tick due; a ring that comes
while the tick runs is not lost (the tick is due again at once). Two loom models check this shape
(`shm/ring-doorbell/tests/job_model.rs`), with tests that fail without the second look and without
the new sleep.

### Streams whose buffers are dma-bufs

A board file can say a stream's buffers are dma-bufs (`memory = "dma-buf"`), one per buffer, so
that a driver can hand a buffer to hardware. Such a stream can't be answered with StreamRings,
which carries one descriptor for all the buffers.

- A client that can take one descriptor per buffer sends StreamOpenHandles in place of StreamOpen,
  and only to a host that set bit 0 of `features`. It means the same as StreamOpen, and the answer
  is StreamRings for a stream of shared memory and StreamRingHandles for a stream of dma-bufs.
- StreamOpen for a stream of dma-bufs gets Refusal with `NOT_SUPPORTED` (-95), and the stream is
  left untaken. This is what a client from before this addition sees.
- StreamOpenHandles to a host from before this addition is an unknown kind and closes the
  connection, which is why a client looks at `features` first. Such a host has no streams of
  dma-bufs, and StreamOpen takes every stream it has.
- When the host can't get the dma-bufs (no such heap, or the heap refuses), the answer is Refusal
  with the reason as a status: `NOT_FOUND` for a heap that isn't there, `ACCESS`, `NO_MEMORY`, or
  `IO`. The host never makes such a stream out of shared memory instead.

StreamClose is the same for both.

| Descriptor | What it is |
|---|---|
| ring | as above |
| doorbell | as above |
| buffer 0 to `buffers - 1` | one dma-buf each, holding that buffer from offset 0 and at least `buffer_bytes` long. A heap rounds up, so it may be longer |

A client maps the first `buffer_bytes` of each, after
checking that the descriptor is at least that long and that its size can't change: it is a
dma-buf (`fstatfs` gives `DMA_BUF_MAGIC`), or it is sealed against shrinking. The ring, its words
and every check below are the same as for a stream of shared memory; only where buffer `n`'s bytes
are differs. The same memory is what the driver's hardware is given, so a frame is in the buffer
with no copy.

### Streams the consumer fills

On some streams the consumer puts bytes in buffers for the producer: a job's input image, a
configuration, a program. Which streams those are is the device's contract's to say, and the
consumer learns a stream's role from the contract method that named it:

| Contract | The consumer fills | The producer alone fills |
|---|---|---|
| `image.convert/1`, `image.scaler/1`, `image.blend/1` | the job stream (a job's input images) | |
| `npu/1` | the job stream (programs, tensors) | |
| `codec.block/1` | the job stream (a job's work and input buffers) | |
| `usb.function/1` | the data stream (bytes to send) | |
| `camera.isp/1` | the config stream; the input stream | the statistics and output streams |
| `camera.receiver/1`, `camera.frames/1` | | the frame stream |

A consumer maps the buffers of a stream it fills writable, and of any other read-only. Nothing in
the request or the answer differs: the buffers' memory is made for one attachment, only that
consumer and the producer ever see it, and the producer takes nothing in it on trust (it reads a
buffer once, into memory of its own, and checks the copy). `lemnos-client` does this with
`open_stream_writable` and `FrameStream::write`.

When a buffer is the consumer's to write is the contract's rule too. In every contract above: the
consumer writes a buffer before it posts the job that names it, and leaves it alone until that
job's completion has arrived; a buffer that arrived as a frame is the consumer's until it returns
it. A write at any other time races the producer or its hardware, and costs the consumer its own
result and nothing else.

On a stream of dma-bufs a device shares the memory, so the consumer tells the kernel around each
access by the processor (`DMA_BUF_IOCTL_SYNC`): start and end of a write around the copy, and
start and end of a read from when a frame is taken to when it is returned. The host does the same
around its own accesses.

`stride` is `buffer_bytes` rounded up to a multiple of 4096: a shared pool holds buffer `b` at
`b × stride`. A frame is an entry naming the pool buffers it occupies (one per plane), with a
32-byte metadata payload (`FrameInfo`): sequence, identity, length, job-end reason (0 for a frame) and end time, little-endian. Its time is the frame's
`CLOCK_MONOTONIC` time. A job is one sample of the job ring, whose bytes are the job.

The job acks word is the number of jobs the host has collected. The consumer posts a job only
while fewer than `job_slots` are waiting, which it knows from that word, so the job ring can't
overrun: a job posted beyond that is refused, not sent.

### Job-end reasons

A job that ends without a result is a zero-buffer entry on the frame ring, in order with the results:
its `reason` is nonzero and its bytes are 0 (see [`ring.md`](ring.md) and [`FrameInfo`](../engine/wire/src/ring.rs)).
A result the block ran and flagged bad is a frame of 0 bytes whose reason is `failed`. The codes, each
with the one word a reply names it by:

| Code | Word | Meaning |
| --- | --- | --- |
| 1 | `failed` | The block ran the job and reported that it failed. Only that. |
| 2 | `timeout` | The job's time ran out, or the stream stopped with it in flight. |
| 3 | `not-lent` | The job names a lent input the block was never lent. |
| 4 | `identity-mismatch` | A lent buffer's frame identity is not the job's identity. |
| 5 | `size-or-stride` | A lent buffer's size or stride does not fit the block's input. |
| 6 | `wedged` | The block is wedged: a reset did not recover it. Only a board restart frees it. |
| 7 | `busy` | The job names a buffer that is held or in use: by a consumer, by a job in flight, or not offered to the block. |
| 8 | `bad-config` | The job's configuration record is refused: a layout or field the block cannot run, or an image the block cannot take. |

**An unknown code is a failure of its own kind, never a known one.** A consumer keeps the number of an unknown
code and shows it as `unknown job-end reason N`; it is not read as `failed`, and a future word is not hidden
under an old one. The client's `JobReason` keeps the raw number (`Unknown(n)`) and prints it that way.

These eight codes are part of the shared-rings part: adding one moves that part's hash, so the part is
refused by name at the handshake by a build that does not know it.

### What each side checks

The peer is not trusted. Everything the host reads from the consumer is read through the shm
crates, which check every index, length and stamp against the shape they read once, and never
trust a word twice.

- A frame's entry must name pool buffers the consumer's pool has, and its metadata must be exactly
  the 32 bytes. A frame's length must be at most the stream's frame size.
- The host reads the consumer's holds at one instant and cuts off a consumer whose marks are stuck
  past the hold time. A cut-off consumer's stream faults.
- A job is one sample of the job ring. A job the reader lost because the consumer published past
  the ring's capacity is an error: the consumer broke the rules.

A consumer that breaks these loses the stream: the host sets its end word to faulted (2) and rings
the doorbell. Nothing else is affected: not the connection, not other streams. A fresh StreamOpen
starts over on new memory.

The ring carries a job's bytes without reading them, so whether they are a job is for the driver to
say. A driver whose contract calls bytes that are no job a broken consumer ends the stream the same
way (`StreamEndpoint::fault_consumer`): state 2, the doorbell, and the jobs still queued are gone.
A job that decodes but can't be run is not that: it completes as failed, or is counted as dropped,
as its contract says, and the stream stays open.

## Endpoints

A USB function's two bulk endpoints (a board's gadget with a FunctionFS function, see
the gadget example in [boards](boards.md)) can be handed to one client, which reads and writes them itself. The
daemon keeps the function, its control endpoint and the bus; the client gets only the bulk pair.
EndpointsOpen is sent only to a host that set bit 4 (value 16) of `features` (rule 10). The three
frames are `added` to the core: they are left out of the core hash, and a host without them refuses
the kind alone with `UnknownKind`.

EndpointsOpenEnd is the same request for a client that wants the END descriptor too. It is sent only
to a host that set `ENDPOINTS_END` (value 64) in `features`: a host without that bit is never
sent it, and a client that wants it refuses by name, `NOT_SUPPORTED`, without sending anything. The
answer is EndpointsEnd, with three descriptors over `SCM_RIGHTS`: OUT, IN, then END. END is the read
end of a pipe whose write end the host keeps for this hold. The host closes that write end when the
hold is over for good, so END reads EOF or hangs up: on EndpointsClose, when the connection goes, when
the device is taken off or reloaded, and when the driver says its endpoints have ended. A holder
that sees END readable closes all three and asks again; `Endpoints` (kind 33) is unchanged and gets
no END.

EndpointsOpen takes the pair for this connection. The answer is Endpoints, with two descriptors over
`SCM_RIGHTS` in one message: the OUT endpoint's first, then the IN endpoint's. A client reads them
with `recvmsg`, as for StreamHandles, and closes the connection on an Endpoints that came with other
than two descriptors. The descriptors are the function's endpoint files, opened blocking and apart
from the files the function's own transfers use: a read, write or AIO submit made while the function
is down waits for the host to enable the endpoint (`ffs_epfile_wait_ep`). A holder's copies share
the open file description of what it was lent, so a flag it sets reaches only those copies, never the
function's own files. A holder that wants `EAGAIN` instead opens the endpoint again with
`O_NONBLOCK` through `/proc/self/fd`, as the holder checks do (see What a holder sees). The host
keeps its own copies, which it never reads while the pair is held.

| Refusal | Why |
|---|---|
| `BUSY` | another connection holds the pair |
| `NO_DEVICE` | the function is not enabled |
| `NOT_SUPPORTED` | the device's driver can't lend them, or the function isn't one bulk OUT and one bulk IN |
| `NOT_FOUND` | no such device |

Asking again on the connection that holds the pair gets new descriptors for the same hold. `BUSY`
is the only answer to another connection while a hold stands.

EndpointsClose gives the pair up and is answered with an empty Reply; `NOT_FOUND` when this
connection holds none. A connection that closes gives it up (rule 6). While a connection holds the
pair, the host serves no bytes on it itself: the data stream of `usb.function/1` waits, and the
control requests on endpoint 0 are still answered by the host, as they are without a client.

The pair outlives a suspend. The kernel would keep it working across a host disconnect, a bus reset
and a configuration change too, but the usb-gadget driver ends its endpoints when the host takes the
configuration away (FunctionFS `DISABLE` or `UNBIND`), so a holder lets go at once instead of meeting
an error later, and takes the pair again once the host configures it. While the function is down,
reads, writes and AIO submits get `EAGAIN`, and a transfer in flight when it went down fails with
`ESHUTDOWN` once.

The hold ends for good only when the host ends it, and END (below) says so. The daemon ends it when
the holder releases the pair or goes, when the device is switched off, reloaded or shut down, and
when its driver says its endpoints have ended. After that the descriptors are dead, and a holder
closes all three and asks again.

### What a holder sees

Measured on the QEMU harness (`testing/crates/gadget-check`, the holder checks) with the pinned
7.3.3 kernel, with the holder a client of lemnosd (`usb_endpoints_end`) and the daemon its own
process. The holder measures through its own `O_NONBLOCK` opens of the lent endpoints; on the lent
blocking files, a request that gets `EAGAIN` here waits instead. Rows: (a) a blocking read in flight, (b) a queued AIO read, (c) a write after the event, (d)
a new read afterwards. Each cell is the code the holder gets. ESHUTDOWN is returned once; every later
call while the function is down gets EAGAIN.

| Case | (a) read in flight | (b) AIO in flight | (c) write | (d) new read | What the holder does |
|---|---|---|---|---|---|
| 1 host disconnect (port off) | ESHUTDOWN | ESHUTDOWN | EAGAIN | EAGAIN | END hangs up (the driver ends its endpoints); the kernel would keep the same descriptors working after on and bulk |
| 2a suspend, resume | keeps waiting, no code | not measured | not measured | waits, then takes the host's bytes | nothing: the same descriptors; END stays open |
| 2b bus reset | ESHUTDOWN | not measured | not measured | waits for the host to configure, then works | END hangs up; the kernel keeps them working once the host reconfigures |
| 3 configuration 0, then 1 | ESHUTDOWN | new AIO EAGAIN | EAGAIN | EAGAIN | END hangs up; the kernel keeps them working again after configuration 1 |
| 4 UDC unbound; the daemon binds it again | ESHUTDOWN | ESHUTDOWN | EAGAIN, not ENODEV | EAGAIN, not ENODEV | END hangs up; the daemon keeps ep0 open and binds again on the same descriptors, and the holder takes the pair again |
| 5 daemon switches the device off (client `set_power`) | not measured as sync | ESHUTDOWN | EAGAIN | EAGAIN; descriptors live | keeps its copies: umount and remount are EBUSY until it closes them; END hangs up |
| halted OUT endpoint (host SET_FEATURE halt) | keeps waiting, no code | not measured | not measured | takes the bytes once the host clears the halt | nothing |
| pending control request on ep0 (no data stream: the daemon stalls it at once) | keeps waiting, no code (the request is not on the pair) | not measured | not measured | not measured | the host sees the stall (EPIPE); the pair sees nothing |
| 6 the daemon's process dies with the pair held | keeps waiting, no code; then takes the host's bytes and writes them back | not measured | waits (write), not measured as an errno | waits, then takes the host's bytes | keeps its copies. END hangs up at once. A new daemon does not bind the gadget while the copies are open; once the holder closes them, it lends the pair and END again |

Notes on case 6: the endpoints stay enabled while the holder's copies are open, so the host still sees
the device and the reads and writes wait for it rather than failing. On a same-namespace mount, the
new daemon's enable opens `ep0` again and the kernel refuses the descriptors while the endpoint files
are open (`ESRCH` is seen on active FunctionFS mounts; `EBADFD` on other ep0 states), so the daemon
logs the errno and the holders it can see, and reports the instance as `still held`. Past
`HELD_LIMIT` (10 s) the instance is adopted as it is, when its descriptors are the ones the gadget
wrote: the new `ep0` is opened and not written to ([The daemon](daemon.md), "A gadget comes back by
itself"). END is the only signal that the old daemon is gone.

Two things can mislead. `ENODEV` never reaches a holder that keeps a file open: the function stays
enabled while any copy is open, so the code alone cannot tell case 1 (host away) from case 4 (gadget
unbound). Only END, and the function's `state` method, tell them apart. A write in the wrong
direction gets `EBADMSG` and halts the endpoint.

### The END descriptor

END is the third descriptor of `EndpointsEnd` (above). The host writes nothing to it. It reads EOF,
or hangs up, once the host ends the hold for good: a release, the holder going away, the device
switched off or reloaded, or the driver's endpoints ended. The usb-gadget driver ends its endpoints
when its stall watch takes the gadget down, when the host lets it go, and when the host takes its
configuration away, so the holder lets go at once and offers the link again once the gadget is
configured. A holder that sees END readable closes all
three descriptors and asks again. A holder that sees only `ESHUTDOWN` or `EAGAIN` keeps its
descriptors and retries: the function is down for now.

A holder that keeps its copies blocks a remount of the function's mount (EBUSY), so the daemon's
setup of a gadget that a previous holder still has open cannot remount until that holder closes them.
END is how the holder learns that it must. A new daemon's enable does not reattach ep0 while those
copies are open: the kernel refuses the descriptors (`still held`, with the holders named), and past
`HELD_LIMIT` (10 s) the gadget adopts the instance as it is when its descriptors are the gadget's own.

A controller that lets go of the gadget ends the hold: the usb-gadget driver ends its endpoints, END
hangs up, and the holder closes every copy at once. The daemon keeps ep0 and the endpoint files open
and binds the gadget again by writing `UDC`, so nothing is described again and a copy not yet closed
is still a valid endpoint (case 4 above). While the gadget is down the daemon lends no new copies
(`NO_DEVICE`). The bridge (`service/orion/src/links.rs`) ends its hold the same way when the
function's `up` or the host's configuration goes, waits until the gadget is up and configured, takes
the pair again and offers it to the comm core with a fresh `LinkOffer` for the same link name. That
offer is Orion's signal to open the link again. A stall the driver's watch finds runs the same path
(`UsbFunction::restart`: the gadget is taken off its controller with its session kept). The check on
a board is in
`testing/board-runs/R1.md`, and the QEMU check `testing/crates/orion-link-check` makes the let-go with the
pinned comm core and a host session on the emulated bus.

### A rebind that keeps the link

The host binds a device again when its driver says what it was bound with is gone, and when a call or
a tick into it overran its deadline and has since returned. A driver that holds a gadget's session
can keep the hold through that (`Lifecycle::rebinding`): `usb-gadget` does when a caller holds the
pair and the gadget is up. The old instance parks its live session (the bound gadget, its ep0 and
endpoint files) in the daemon for the next function on the same controller, and lets go of the
controller; the host keeps END open and keeps the old instance until the new one's first tick has
run, then drops it and lends the new instance the holder's pair again. The new instance's enable,
with the same descriptors, takes the session up as it is: `UDC` is never cleared, nothing is set up
again, the holder's copies keep working, and the session's state (the host's configuration, an idle
bus, a request still to answer) is told to the new instance first, so its `state` is the session's.
It logs `the gadget's session was taken up across the rebind`.

What ends the hold instead, with END hung up: a new enable with other descriptors (the parked
session is taken down; the new instance answers `Lifecycle::took_up_link` with why, and the host's
one line says the link kept across the rebind is dropped because the function changed);
a bind that fails, a switch-off or a shutdown while the old instance is kept (the host logs it, and
the old instance's drop takes its parked session down: a parked session is never left behind);
and a new instance that did not take the link up or is refused the holder's pair. A switch-off ends the hold first and
waits up to 1 s for the holder to release before the function goes, so a holder that lets go when
END says so never has its endpoints fail under it.

Parked sessions live in the daemon's own process, so a restart of `lemnosd` drops the link as before
(case 6 above). The bridge (`service/orion/src/links.rs`) offers the comm core `[OUT, IN, END]`, and
keeps its hold when its watch of the gadget's state ends under a rebind: only END ends the hold, and
the watch is made again.

The QEMU harness checks it end to end (`testing/crates/orion-link-check`, step 5): the daemon's
lane threads are held still while a host session moves bytes, a call into the gadget runs past its
deadline, and after the call returns the device rebinds with the session kept: `UDC` stays set,
the bridge keeps its first offer and every round trip of the session comes back. It does that twice
in a row, then (step 6) the controller lets go and the instance that took the session up sees it
and brings the link back.

### The bus state

The host reports the bus as it sees it on endpoint 0 through the function's `state` method (method
4 of `usb.function/1`). It returns a record of four bools in order: `up`, `configured` (the host
chose the configuration), `suspended` and `request_pending`. A client subscribes to it with
Subscribe, `only_changes` true, and receives a Value whenever one of them changes. That is how a
client learns of a connect, a disconnect, a suspend and a resume. Health reports the gadget
itself: `failed`, with its reason, while the function is down.

## Description

The `bytes` of a Description, in order: a `u16` contract count, then for each contract a
contract record (its tag str, its base hash u64, see Contract hashes below, and a `u16` method
count), then for each method a method record (its id u16, name str, a `u16` parameter count, a
has-out-buffer bool, and, appended to the record, its method hash u64 and an `added` bool), then for
each parameter a parameter record (its name str) followed by its shape. A method's returned shape
follows its parameters. Then a `u16` item count, and for each item
an item record: its kind u8 (0 value, 1 control, 2 action), name str, unit str, exponent i8, min and
max (each a presence bool, then an i64 when present), contract u8, method u16, and field (a presence
bool, then a str when present). Then, appended after the first form, a `u16` count of job methods
and for each a job record: its contract u8 and method u16. Those are started with CallJob. A host
from before job methods ends at the items, and a reader takes that as no job methods. A job method
that names no method above makes the description malformed. Then the trailer described below, and last
the added fields: a `u16` count, and for each a record (contract u8, method u16, the field's hash u64;
see Contract hashes). A host from before the added fields ends at the trailer, and a reader takes that
as no added fields. The method hashes, the `added` bools and the added-field records are new in T1d:
they moved the core hash, which is allowed while nothing is released.

A shape is written as a code u8 (0 unit, 1 bool, 2 u8, 3 u16, 4 u32, 5 u64, 6 i8, 7 i16, 8 i32,
9 i64, 10 f32, 11 f64, 12 str, 13 bytes, 14 option, followed by its shape, 15 array, a u32 length
then its shape, 16 record, a u16 field count, then each field's name str and shape). The codes and
the records are declared where the code is written, and the core hash folds them, so a change to
either moves the core.

**Structs.** A value of a struct type (`#[derive(Encode, Decode)]`, which every argument, result and
record of a contract is) is a block: a u32 byte length, then its fields in order. A reader takes
the block and reads the fields it knows. Bytes left after them are skipped. A field the block ends
before takes its default, so a field a writer from before it did not send reads as the default.
Every field type of such a struct implements `Default`.

Then, appended after the job list, the trailer: three parts. A reader from before them stops at the
job list, and takes the identity as unknown (an empty label, no state, no kind, no reading for any item).

- The identity, one struct block: `label` str (the board's `label`, or the device id when the board
  names none), `bus` str (the bus or block the board names, empty when none), `state` (a presence
  bool, then a u8: 0 running, 1 retrying, 2 off), `reason` str (why the device is not running, or its
  last failure; empty when none), `address` (a presence bool, then a u8: the 7-bit I2C address the
  driver named), `kind` str (the first contract kind that is not `other`, else `other`), and
  `location` str (where the driver says the device is, in words, for what an address cannot say;
  empty when none), and `not_live` (a bool: true when the device's driver is not running, so the description
  is the manifest's alone, with no items and no address or location; absent reads as false). `not_live` is the
  last field of the block: a reader from before it skips it, and a host from before it sends none.
  Then `jobs` and `streams`, and `refusal` (a `Tail` u8, the refusal number of the device frame: 0 none,
  1 absent, 2 failed; a host from before it sends none, which reads as 0). `refusal` is a trailing
  field, so it is left out of the core hash, as the rest of the identity is. Then `stream_layouts`
  (a `Tail` str: `NAME BUFFERS BUFFER_BYTES` for each stream the board declares, joined by a
  space; a host from before it sends none, which reads as empty). It is beside `streams`, not in
  it, so a reader of `streams` from before it reads that text as it did; it moves no hash. Then
  `driven_by` (a `Tail` str: the ids of the devices that alone may drive this one, joined by
  commas, when its board entry says `callers = "users"`; empty when anyone may, and a host from
  before it sends none, which reads as empty). It moves no hash.
- A `u16` contract count, then one block per contract: its `kind` str (`sensor`, `actuator`, ...,
  `other`).
- A `u16` item count, then one block per item, in the order of the items above: `reading` u8 (0
  number, 1 range, 2 switch, 3 text, 4 colour array, 5 three axes, 6 events; the item's own reading, else its
  method's, else one its shape suggests), `step` (a presence bool, then an i64), `warn_low` and
  `warn_high` (each a presence bool, then an i64), and `group` (a presence bool, then a str: the
  items of one group are one vector, each part named by its `field`), and `unit_state` (a presence
  bool, then a u8: 0 known, 1 dimensionless, 2 unknown), and then `real_min`, `real_max` and
  `real_step`, and then `real_warn_low` and `real_warn_high` (each a presence bool, then an f64: the
  range, the step and the warning limits as real numbers in the item's unit, for a float value),
  and then `samples` (a presence bool, then a bool: the value reads the newest of a series of
  samples, its method marked `#[samples]`; the Orion bridge publishes such a value as it changes,
  at the read floor, not at its period). `samples` is the last field of the block, and moves no
  hash. A host from before it sends none, which reads as false. A host from before
  the unit state sends none of the fields from `unit_state` on, and its item's state is decided by its unit string: unknown when
  the string is empty, known otherwise. An item with no real range reads the integer one.
  A float reply (the item's method returns a float, by the manifest's contract, or the named field of
  a record reply does) at a nonzero exponent is refused at bind, as a real declaration at a nonzero
  exponent is; an item whose contract the manifest does not provide is judged by its description alone.

A reading code this build does not know reads as no reading. Every i64 is in the item's exponent
(`raw * 10^exponent`, in its unit), like `min` and `max`. The identity is an addition (a `Tail` in
the code), so it is left out of the core hash: a host that adds it does not refuse a client built
without it.

The added fields come after the trailer, the last bytes of a description. Their count is a `u16`,
then one record per added field of every method, in order: its contract u8, its method u16, and the
field's hash u64. The hash is the one in [Contract hashes](#contract-hashes). A host from before them
ends at the trailer.

### Contract hashes

A contract's **base hash** is a 64-bit FNV-1a over its tag and each of its **base** methods'
hashes, in order. A method's **method hash** is over its number, name, its base parameters (names and
shapes), its base result shape, and whether it fills a buffer or starts a job. A base item is one
not marked `added` in the contract, or marked `#[breaking]` as well (see the
[driver guide](writing-a-driver.md#base-shape-and-additions)). A field marked `added` is left out of
every shape it sits in: a method whose argument struct gained a field keeps its method hash, and the
field has a hash of its own, from its name and shape under its path. The description carries the
base hash of each contract, each method's hash and `added` flag, and the hash of each added field.
They are computed by the `#[contract]` macro and the `Encode` derive, never written by hand.

A typed client checks them when it binds a contract (`Client::open`, `Session::open_typed`,
`AsyncClient::open_typed`), reading the device's description once. The check is in
[the client's typed bind](client.md#the-typed-bind): the base hash must be equal, and every method
the client has (base or added) must be on the device with the same method hash, with every added
field it uses. A refusal names the contract and the method or field, and nothing is called on it.
Calls after the open are not checked again.

No per-contract additions level is written: the per-method check gives the same guarantee and names
the method that is missing. A device that doesn't list the contract's tag is not refused by the
check (the open itself already found the tag).

### The base hashes after JOB-RESULT

The job result form (above, "Long jobs") is in the method hash, so three contracts' base hashes moved
when it was declared. `service/ctl/tests/contract_hashes.rs` pins the new ones. A typed client built
before it for one of these is refused at bind (`ContractMismatch`); every other contract is unchanged.

| Contract | Job methods and their form | Base hash before | Base hash after |
|---|---|---|---|
| `self-test/1` | `run`: bytes (its `Record`) | `0xf5a21f9763c8595b` | `0x6aff59ade5c0bef1` |
| `system.flash/1` | `write`, `verify`: text (fields) | `0x2198953afeadaf6c` | `0xde1c693ee11cc0bf` |
| `system.slots/1` | `install`, `install_file`: text (the slot id) | `0x46f18ccbb6ee837d` | `0xbc090a29d4cfc4a8` |

### The base hashes after OUT-FORM

An out buffer's form (above, "An out buffer's form") is in the method hash, so every contract with a
base method that has an `#[out(text)]` buffer moved its base hash. Seventeen contracts moved. A
contract whose out buffers are all bytes, or that has none, kept its hash. `service/ctl/tests/contract_hashes.rs`
pins the new ones. A typed client built before this for one of these is refused at bind (`ContractMismatch`).

| Contract | Base hash before | Base hash after |
|---|---|---|
| `camera.frames/1` | `0x4ec103655d57e1b6` | `0x84f3fa025a0951e7` |
| `camera.isp/1` | `0x6d0fcd2916131dca` | `0x5a7921cba5b34a20` |
| `camera.receiver/1` | `0x462ed22eba9c5a9d` | `0x95aaa7c9d0ce1d60` |
| `codec.block/1` | `0x7c1ff4f41c048c36` | `0xd2f2f17fc8dbe36a` |
| `gpu-lease/1` | `0xa3b5a2e7c697adaf` | `0xa91d6e77e9cd9ccd` |
| `image.blend/1` | `0x765e6bda04750120` | `0x7cf5511c981abeaa` |
| `image.convert/1` | `0x8530d616c9b440f1` | `0x9dc144130a06746f` |
| `image.scaler/1` | `0xe312a3b1af910972` | `0x35e2e7c622ee88d4` |
| `indicator/1` | `0x5cbf7ddd287da0f4` | `0x78978222dd970f79` |
| `lemnos.files/1` | `0x4925fdd5bdb57ce8` | `0x2481101dc43449a6` |
| `npu/1` | `0x3a868e40c20599e8` | `0x9db6798c8169083f` |
| `system.flash/1` | `0xde1c693ee11cc0bf` | `0xcab60ed5d1098774` |
| `system.identity/1` | `0xfca8957d8d3e73b3` | `0xbdb6627ca69d645f` |
| `system.security-precondition/1` | `0x97a0a781dd7267f4` | `0x436bdf18d866e921` |
| `system.security/1` | `0xabc23d89ae95cd6e` | `0xe060a86af2d91c75` |
| `system.slots/1` | `0xbc090a29d4cfc4a8` | `0xab19a1e7d0b755c6` |
| `usb.function/1` | `0x3ab7a81bc836a499` | `0x16930250d8e9aeaf` |

Four added methods with a text buffer keep their contract's base hash but change their own method
hash, which a typed client checks too: `camera.receiver/1` `embedded_stream` and `source`,
`camera.sensor/1` `identity`, and `system.identity/1` `machine_id`. Unchanged contracts:
`accelerometer`, `camera.sensor` (base), `fan-control`, `fan`, `gyroscope`, `isp.isp600`, `isp.pisp`,
`lens`, `light`, `magnetometer`, `orientation`, `pixels`, `power-monitor`, `power-switch`, `raw-bus`,
`self-test`, `system.reboot`, `temperature`.

A shape is a u8 code: 0 unit, 1 bool, 2 u8, 3 u16, 4 u32, 5 u64, 6 i8, 7 i16, 8 i32, 9 i64, 10 f32,
11 f64, 12 str, 13 bytes, 14 option (followed by its shape), 15 array (a u32 length, then its shape),
16 record (a u16 count, then each field's name str and shape). Shapes nest at most 8 deep.

### The base hashes at L1a and at L1

What a consumer built at one point sees at another is a fact of these hashes, so they are written
here, as `layout::contract_hash` computes them for each contract (`service/ctl/tests/contract_hashes.rs`
pins the current ones, so a change to any of them is a visible diff). L1a is `d6b9361d`, L1 is
`bded77a0`; the hashes at L1 are also those of the tree where this table was written, since no
contract's base moved after L1 until then.

| Contract | Base hash at L1a | Base hash at L1 | |
|---|---|---|---|
| `accelerometer/1` | `0xfa7617318969b33f` | `0xfa7617318969b33f` | same |
| `camera.frames/1` | `0x4ec103655d57e1b6` | `0x4ec103655d57e1b6` | same |
| `camera.isp/1` | `0x6d0fcd2916131dca` | `0x6d0fcd2916131dca` | same |
| `camera.receiver/1` | `0x462ed22eba9c5a9d` | `0x462ed22eba9c5a9d` | same |
| `camera.sensor/1` | `0x33b860b02987233d` | `0x4d6f4b4bddf78636` | **changed**: `Mode.readout_ps` (F2h) and `InForce.clamped` (F2h2) were appended with no `#[added]` |
| `codec.block/1` | `0x7c1ff4f41c048c36` | `0x7c1ff4f41c048c36` | same |
| `fan-control/1` | `0xdc53417ac6ad2dff` | `0xdc53417ac6ad2dff` | same |
| `fan/1` | `0x5dab136ed5227ce1` | `0x5dab136ed5227ce1` | same |
| `gpu-lease/1` | `0xa3b5a2e7c697adaf` | `0xa3b5a2e7c697adaf` | same |
| `gyroscope/1` | `0x6af97be3acc54eb3` | `0x6af97be3acc54eb3` | same |
| `image.blend/1` | `0x765e6bda04750120` | `0x765e6bda04750120` | same |
| `image.convert/1` | `0x8530d616c9b440f1` | `0x8530d616c9b440f1` | same |
| `image.scaler/1` | `0xe312a3b1af910972` | `0xe312a3b1af910972` | same |
| `indicator/1` | `0x5cbf7ddd287da0f4` | `0x5cbf7ddd287da0f4` | same |
| `isp.isp600/1` | `0x5ac20894f91acb06` | `0x5ac20894f91acb06` | same |
| `isp.pisp/1` | `0x613d73681c661b8b` | `0x613d73681c661b8b` | same |
| `lemnos.files/1` | (not there) | `0x4925fdd5bdb57ce8` | new after L1a |
| `lens/1` | `0xfec59427684e7db9` | `0xfec59427684e7db9` | same |
| `light/1` | `0x9afc706b53f2c641` | `0x9afc706b53f2c641` | same |
| `magnetometer/1` | `0x73b25422f7a40397` | `0x73b25422f7a40397` | same |
| `npu/1` | `0x3a868e40c20599e8` | `0x3a868e40c20599e8` | same |
| `orientation/1` | `0x46613173c6345352` | `0x46613173c6345352` | same |
| `pixels/1` | `0xb320c90394119c89` | `0xb320c90394119c89` | same |
| `power-monitor/1` | `0x0790b8ea27f1ec99` | `0x0790b8ea27f1ec99` | same |
| `power-switch/1` | `0x690283d9620e96aa` | `0x690283d9620e96aa` | same |
| `raw-bus/1` | `0xee5acf1cc8c01e10` | `0xee5acf1cc8c01e10` | same |
| `self-test/1` | (not there) | `0xf5a21f9763c8595b` | new after L1a |
| `system.flash/1` | `0x2198953afeadaf6c` | `0x2198953afeadaf6c` | same |
| `system.identity/1` | `0xfca8957d8d3e73b3` | `0xfca8957d8d3e73b3` | same base hash; method 5 `machine_id` appended with `#[added]` (the machine id, `docs/slots.md`, "The machine id"); the base hash does not move |
| `system.reboot/1` | `0xface08cdca5b68c0` | `0xface08cdca5b68c0` | same base hash; method 2 `reboot_to` appended with `#[added]` (the way back on request, `docs/slots.md`); the base hash does not move |
| `system.security-precondition/1` | (not there) | `0x97a0a781dd7267f4` | new after L1a |
| `system.security/1` | (not there) | `0xabc23d89ae95cd6e` | new after L1a |
| `system.slots/1` | `0xfded591dd9d79823` | `0x46f18ccbb6ee837d` | **changed**: methods 13 `list_page` (M8b) and 14 `info` (I5g) were appended with no `#[added]` |
| `temperature/1` | `0xc77f0ded2da1235c` | `0xc77f0ded2da1235c` | same |
| `usb.function/1` | `0x7c04d728d3f6f4e8` | `0x3ab7a81bc836a499` | **changed**: method 11 `ifname` (R1e) was appended with no `#[added]` |

Three contracts moved their base between L1a and L1: `camera.sensor/1`, `system.slots/1` and
`usb.function/1`. Each gained something with no `#[added]` mark, so it is base. A typed client built at
L1a for one of those three is refused at bind by a service at L1 or later, and the reverse; a client of any
other contract is not. The refusal is
`Error::ContractMismatch`, status `VERSION_MISMATCH` (C: `LEMNOS_E_VERSION_MISMATCH`, -4097), text
``contract camera.sensor/1: a base method is laid out differently (the device's base hash 0x4d6f4b4bddf78636, this client's 0x33b860b02987233d)``
for a client built at L1a against a service at L1; nothing was called. `camera.receiver/1` gained two methods,
`inputs` and `input` (methods 13 and 14), and kept its base hash because both are marked `#[added]`. Fields
and methods marked `#[added]` leave the base hash alone (the test `an_added_field_does_not_move_the_base_or_the_method_hash`
in `engine/core/src/layout.rs`). A tool that learns a device from its description (`lemnos-ctl`, the
the bridge) and the C API's `lemnos_open` run no bind check, and are not refused by a base hash.

## Events

A host sends an Event to a client that said `events: true` in its Hello, from that Hello onward.
The rules a client can rely on:

- Each change to a device's state, reason or health is sent as an Event. The Event carries the
  device's state and health as they are at send time, so it carries every change made before it.
- A change of health needs no change of state: the daemon looks at every device's health about
  four times a second, and a device whose health differs from what a client was last sent gets an
  Event within about a quarter of a second. Health is not sent again while it stays the same.
- A device whose driver is in a call is not looked at until the call returns, so its Event can
  come a little later than the change.
- Changes between two sends may come as one Event. An Event for a state change may repeat health
  the client already has (a device that retries sends one per retry), and a flapping health is
  sent at most once per look, so a client that reads Events sees each change once and never a
  flood. The newest Event for a device is its current state and health.
- A client that listed the devices and keeps reading gets every later change of state or reason on
  each of them. It does not need to list again to learn of a device that comes up later.

## Test vectors

Each vector is one complete frame.

### hello

`Hello { core: 0xf80283e5b2e1835d, lemnos: "1.0.0", version: 1, name: "tool", events: true, parts: the eight part records }`

<!-- vector: hello -->
```hex
d1 00 00 00 01 00 5d 83 e1 b2 e5 83 02 f8 31 2e 30 2e 30 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 01 00 04 00 00 00 74 6f 6f 6c 01 98 00 00 00 0e 73 74 72 65 61 6d 2d 68 61 6e 64 6c 65 73 ed a5 df c8 2e fb 32 5b 08 70 61 63 6b 61 67 65 73 68 f9 b4 04 c4 26 8f 81 04 6a 6f 62 73 f5 89 af 6f 86 35 30 35 0c 73 68 61 72 65 64 2d 72 69 6e 67 73 91 0a 33 e8 33 68 1c 98 09 65 6e 64 70 6f 69 6e 74 73 d9 f9 a7 62 23 34 60 03 0d 63 6f 6e 73 75 6d 65 72 2d 68 6f 6c 64 51 cd 10 65 f0 74 e0 cd 0c 66 72 61 6d 65 2d 73 74 61 72 74 73 26 ef 3b ad 06 a8 a7 2f 08 6a 6f 62 2d 62 65 6c 6c d5 62 7b 83 3f c2 06 d5
```

### welcome

`Welcome { core: 0xf80283e5b2e1835d, lemnos: "1.0.0", version: 1, features: 0, host: "h", parts: the eight part records }`

<!-- vector: welcome -->
```hex
d5 00 00 00 02 00 5d 83 e1 b2 e5 83 02 f8 31 2e 30 2e 30 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00 00 00 00 00 00 01 00 00 00 68 98 00 00 00 0e 73 74 72 65 61 6d 2d 68 61 6e 64 6c 65 73 ed a5 df c8 2e fb 32 5b 08 70 61 63 6b 61 67 65 73 68 f9 b4 04 c4 26 8f 81 04 6a 6f 62 73 f5 89 af 6f 86 35 30 35 0c 73 68 61 72 65 64 2d 72 69 6e 67 73 91 0a 33 e8 33 68 1c 98 09 65 6e 64 70 6f 69 6e 74 73 d9 f9 a7 62 23 34 60 03 0d 63 6f 6e 73 75 6d 65 72 2d 68 6f 6c 64 51 cd 10 65 f0 74 e0 cd 0c 66 72 61 6d 65 2d 73 74 61 72 74 73 26 ef 3b ad 06 a8 a7 2f 08 6a 6f 62 2d 62 65 6c 6c d5 62 7b 83 3f c2 06 d5
```

### list

`List { id: 1 }`

<!-- vector: list -->
```hex
06 00 00 00 03 00 01 00 00 00
```

### device

`Device { id: 1, device: 2, name: "a", driver: "b", tags: "c/1", state: 1, health: 2, reason: "r", link: "d", jobs: "1a:3/4", refusal: 0, stall: 2, stall_since: 5, stall_ended: 9, stall_reason: "s" }`

<!-- vector: device -->
```hex
48 00 00 00 04 00 01 00 00 00 02 00 00 00 01 00 00 00 61 01 00 00 00 62 03 00 00 00 63 2f 31 01 02 01 00 00 00 72 01 00 00 00 64 06 00 00 00 31 61 3a 33 2f 34 00 02 05 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 01 00 00 00 73
```

A host from before `link` sends the same frame without its last five bytes (length `22`), and a
client reads that as `link: ""`. A host from before `refusal` sends it without its last byte, and
a reader takes that as `refusal` `0` (none). A host from before the stall sends it without its
last 22 bytes, and a reader takes that as no stall.

### list-done

`ListDone { id: 1 }`

<!-- vector: list-done -->
```hex
06 00 00 00 05 00 01 00 00 00
```

### open

`Open { id: 2, device: "", tag: "c/1" }`

<!-- vector: open -->
```hex
11 00 00 00 06 00 02 00 00 00 00 00 00 00 03 00 00 00 63 2f 31
```

### opened

`Opened { id: 2, device: 3, contract: 1 }`

<!-- vector: opened -->
```hex
0b 00 00 00 07 00 02 00 00 00 03 00 00 00 01
```

### describe

`Describe { id: 3, device: 3 }`

<!-- vector: describe -->
```hex
0a 00 00 00 08 00 03 00 00 00 03 00 00 00
```

### description

`Description { id: 3, bytes: [9] }`

<!-- vector: description -->
```hex
0b 00 00 00 09 00 03 00 00 00 01 00 00 00 09
```

### call

`Call { id: 7, device: 3, contract: 1, method: 2, reply_capacity: 16, args: [aa, bb] }`

<!-- vector: call -->
```hex
17 00 00 00 0a 00 07 00 00 00 03 00 00 00 01 02 00 10 00 00 00 02 00 00 00 aa bb
```

### reply

`Reply { id: 7, bytes: [1] }`

<!-- vector: reply -->
```hex
0b 00 00 00 0b 00 07 00 00 00 01 00 00 00 01
```

### subscribe

`Subscribe { id: 8, device: 3, contract: 0, method: 1, period_us: 5000, only_changes: true }`

<!-- vector: subscribe -->
```hex
16 00 00 00 0c 00 08 00 00 00 03 00 00 00 00 01 00 88 13 00 00 00 00 00 00 01
```

### subscribed

`Subscribed { id: 8, subscription: 4, period_us: 5000 }`

<!-- vector: subscribed -->
```hex
16 00 00 00 0d 00 08 00 00 00 04 00 00 00 00 00 00 00 88 13 00 00 00 00 00 00
```

### unsubscribe

`Unsubscribe { id: 9, subscription: 4 }`

<!-- vector: unsubscribe -->
```hex
0e 00 00 00 0e 00 09 00 00 00 04 00 00 00 00 00 00 00
```

### value

`Value { subscription: 4, stamp_ns: 1000, bytes: [5, 6] }`

<!-- vector: value -->
```hex
18 00 00 00 0f 00 04 00 00 00 00 00 00 00 e8 03 00 00 00 00 00 00 02 00 00 00 05 06
```

### set-power

`SetPower { id: 10, device: 3, on: false }`

<!-- vector: set-power -->
```hex
0b 00 00 00 10 00 0a 00 00 00 03 00 00 00 00
```

### stream-open

`StreamOpen { id: 11, device: 3, name: "s" }`

<!-- vector: stream-open -->
```hex
0f 00 00 00 11 00 0b 00 00 00 03 00 00 00 01 00 00 00 73
```

### stream-ready

`StreamRings { id: 11, buffers: 4, descriptors: 8, buffer_bytes: 256, frame_slots: 4, job_slots: 2, job_bytes: 8, working: 1, kind: 0 }`

<!-- vector: stream-rings -->
```hex
23 00 00 00 12 00 0b 00 00 00 04 00 00 00 08 00 01 00 00 04 00 00 00 02 00 00 00 08 00 00 00 01 00 00 00 00 00 00 00
```

### stream-close

`StreamClose { id: 12, device: 3, name: "s" }`

<!-- vector: stream-close -->
```hex
0f 00 00 00 15 00 0c 00 00 00 03 00 00 00 01 00 00 00 73
```

### stream-open-handles

`StreamOpenHandles { id: 13, device: 3, name: "s" }`

<!-- vector: stream-open-handles -->
```hex
0f 00 00 00 16 00 0d 00 00 00 03 00 00 00 01 00 00 00 73
```

### stream-open-bell

`StreamOpenBell { id: 14, device: 3, name: "s", hold: 2, handles: true }` (the job-bell part)

<!-- vector: stream-open-bell -->
```hex
14 00 00 00 2e 00 0e 00 00 00 03 00 00 00 01 00 00 00 73 02 00 00 00 01
```

### stream-handles

`StreamRingHandles { id: 13, buffers: 4, descriptors: 11, buffer_bytes: 256, frame_slots: 4, job_slots: 2, job_bytes: 8, plane_bytes: [], working: 1, kind: 0 }`

<!-- vector: stream-ring-handles -->
```hex
27 00 00 00 17 00 0d 00 00 00 04 00 00 00 0b 00 01 00 00 04 00 00 00 02 00 00 00 08 00 00 00 00 00 00 00 01 00 00 00 00 00 00 00
```

### stream-handles-planes

`StreamRingHandles { id: 14, buffers: 2, descriptors: 11, buffer_bytes: 256, frame_slots: 2, job_slots: 1, job_bytes: 0, plane_bytes: [192 as u32 LE, 64 as u32 LE], working: 0, kind: 0 }`

<!-- vector: stream-ring-handles-planes -->
```hex
2f 00 00 00 17 00 0e 00 00 00 02 00 00 00 0b 00 01 00 00 02 00 00 00 01 00 00 00 00 00 00 00 08 00 00 00 c0 00 00 00 40 00 00 00 00 00 00 00 00 00 00 00
```

### packages

`Packages { id: 14 }`

<!-- vector: packages -->
```hex
06 00 00 00 18 00 0e 00 00 00
```

### package

`Package { id: 14, path: "/p", driver: "d", reason: "" }`

<!-- vector: package -->
```hex
15 00 00 00 19 00 0e 00 00 00 02 00 00 00 2f 70 01 00 00 00 64 00 00 00 00
```

### packages-done

`PackagesDone { id: 14, mode: 1, note: "" }`

<!-- vector: packages-done -->
```hex
0b 00 00 00 1a 00 0e 00 00 00 01 00 00 00 00
```

### event

`Event { device: 3, state: 0, health: 0, reason: "", refusal: 0 }`

<!-- vector: event -->
```hex
0d 00 00 00 13 00 03 00 00 00 00 00 00 00 00 00 00
```

The `refusal` byte is the last of the frame: a host from before it sends the frame without it, and a
reader takes that as `refusal` `0` (none).

### call-job

`CallJob { id: 15, device: 3, contract: 0, method: 4, args: [aa] }`

<!-- vector: call-job -->
```hex
12 00 00 00 1b 00 0f 00 00 00 03 00 00 00 00 04 00 01 00 00 00 aa
```

### job-started

`JobStarted { id: 15, job: 0x100000002 }`

<!-- vector: job-started -->
```hex
0e 00 00 00 1c 00 0f 00 00 00 02 00 00 00 01 00 00 00
```

### job-progress

`JobProgress { job: 0x100000002, done: 5, total: 10 }`

<!-- vector: job-progress -->
```hex
1a 00 00 00 1d 00 02 00 00 00 01 00 00 00 05 00 00 00 00 00 00 00 0a 00 00 00 00 00 00 00
```

### job-done

`JobDone { job: 0x100000002, status: 0, bytes: [7] }`

<!-- vector: job-done -->
```hex
13 00 00 00 1e 00 02 00 00 00 01 00 00 00 00 00 00 00 01 00 00 00 07
```

### job-cancel

`JobCancel { id: 16, job: 0x100000002 }`

<!-- vector: job-cancel -->
```hex
0e 00 00 00 1f 00 10 00 00 00 02 00 00 00 01 00 00 00
```

### endpoints-open

`EndpointsOpen { id: 17, device: 3 }`

<!-- vector: endpoints-open -->
```hex
0a 00 00 00 20 00 11 00 00 00 03 00 00 00
```

### endpoints

`Endpoints { id: 17 }`, with two descriptors.

<!-- vector: endpoints -->
```hex
06 00 00 00 21 00 11 00 00 00
```

### endpoints-close

`EndpointsClose { id: 18, device: 3 }`

<!-- vector: endpoints-close -->
```hex
0a 00 00 00 22 00 12 00 00 00 03 00 00 00
```

### endpoints-open-end

`EndpointsOpenEnd { id: 17, device: 3 }`

<!-- vector: endpoints-open-end -->
```hex
0a 00 00 00 28 00 11 00 00 00 03 00 00 00
```

### endpoints-end

`EndpointsEnd { id: 17 }`, with three descriptors: OUT, IN, then END.

<!-- vector: endpoints-end -->
```hex
06 00 00 00 29 00 11 00 00 00
```

### refusal

`Refusal { id: 12, status: -2, text: "no" }`

<!-- vector: refusal -->
```hex
10 00 00 00 14 00 0c 00 00 00 fe ff ff ff 02 00 00 00 6e 6f
```

### call-token

`CallToken { id: 21, device: 3, contract: 1, method: 2, reply_capacity: 8, token: 0x0102030405060708, args: [09, 0a] }`

<!-- vector: call-token -->
```hex
1f 00 00 00 2b 00 15 00 00 00 03 00 00 00 01 02 00 08 00 00 00 08 07 06 05 04 03 02 01 02 00 00 00 09 0a
```

### call-outcome

`CallOutcome { id: 22, token: 0x0102030405060708 }`

<!-- vector: call-outcome -->
```hex
0e 00 00 00 2c 00 16 00 00 00 08 07 06 05 04 03 02 01
```

### outcome-is

`OutcomeIs { id: 22, state: 1 (applied), status: 0 }`

<!-- vector: outcome-is -->
```hex
0b 00 00 00 2d 00 16 00 00 00 01 00 00 00 00
```

### health

`Health { id: 23 }`

<!-- vector: health -->
```hex
06 00 00 00 2f 00 17 00 00 00
```

### health-is

`HealthIs { id: 23, alive: true, total: 5, running: 3, degraded: 1, failed: 1, retrying: 1, off: 1, held: 2 }`

<!-- vector: health-is -->
```hex
23 00 00 00 30 00 17 00 00 00 01 05 00 00 00 03 00 00 00 01 00 00 00 01 00 00 00 01 00 00 00 01 00 00 00 02 00 00 00
```
