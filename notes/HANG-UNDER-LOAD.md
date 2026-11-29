# HANG-UNDER-LOAD: a working device judged hung under load

The TODO row `HANG-UNDER-LOAD` is closed: a call is hung only after its deadline of time it could
have run (engine/host/src/contain/lane.rs, docs/daemon.md "A deadline on a loaded machine"), with
the cap at 8 times the deadline. The sections after this one are the orion-link stanza's history
from before the fix.

## The fan case (lander t8), red before and green after

`service/lemnosd/tests/controller_on_fakes.rs`
`the_controller_binds_to_the_fakes_and_follows_its_curve`, with its board at the harness's 500 ms
deadline (stricter than the product's 2 s; SPIN-SWEEP's 60 s raise taken out), alone in a user unit
under `CPUQuota` with `CPUQuotaPeriodSec=1s` (the kernel's longest period, so each throttle is a
long stretch on the run queue). No load was added. "Before" is next fa6296f1, before the rule;
"after" is this change. Host warnings go to the test's output.

| quota | before | after |
|---|---|---|
| 0.3% | 3 of 3 FAIL: 9 calls judged hung, a rebind, "the duty fell from 816 to 300" | 3 of 3 pass, no deadline line, one bind |
| 0.2% | 7 of 7 FAIL: 10 judged hung, rebinds | 10 of 10 pass, no deadline line, one bind |
| 0.1% | t8's own line: fan-control bound 3 times, "the duty fell from 816 to 300 in 0.10 s" | no deadline line, one bind; the slew check fails ("fell from 716 to 616 in 0.10 s"): the controller ticks about every 2 s at 0.1%, and one 2 s step of the 50/s slew is past the check's one second of slack. Not a rebind. Since FAN-SLEW the check bounds each step by 50/s times the time since the tick before it, measured from its readings: 3 of 3 pass at 0.1%, and a planted law that steps 3 times too far, or jumps, still fails |

Before, a starved call was judged hung at its wall deadline and the controller rebound, starting
again at the curve. The rule's first form (landed in 91447a64) still let three cases through,
found by these runs and fixed here:

- The kernel adds a run-queue wait only at the thread's next turn on a CPU, so a lane thread
  starved for the whole sample window showed no growth. A thread runnable (`R` in its own
  `/proc/thread-self/stat`) with no CPU time in the window has waited the whole window.
- A caller queued behind a starved lane was refused `TIMED_OUT` at its wall deadline (the client's
  `open`, "the device can't be described now"). It now waits by the same rule.
- fan-control's lane thread, in a call on the fan's or the zone's lane, is asleep waiting for it;
  and a lane thread can be asleep on a lock a starved thread holds. The counts of the lanes it is in
  a call on are taken with its own, and the judging thread's own lateness (it looked later than it
  asked, so the process was not let run) extends the deadline.

A real hang is still reported: asleep in its driver, one window after its deadline
(`a_real_call_asleep_is_hung_one_window_after_its_deadline`, the kernel's own counts); running and
never returning, within the cap (`a_real_call_that_runs_and_never_returns_is_hung_within_the_cap`);
waiting on a hung lane, one window after its own deadline. Without counts (no `CONFIG_SCHED_INFO`)
the wall deadline holds (`a_lane_without_its_schedstat_keeps_the_wall_deadline`,
`an_unreadable_wait_keeps_the_wall_deadline`). Each new branch was taken out once and its test
failed.

## FAN-SLEW's first train (ltrain 30, 2026-11-29): red on a flush bound, not on the fan

The first gate of FAN-SLEW went red in the features step on a test FAN-SLEW does not touch:
`drivers/slot-store/src/flush.rs` `a_real_fdatasync_on_a_dup_of_the_file_completes`, a real
`fdatasync` on a file in the train's TMPDIR (NVMe, btrfs) that had not returned within the test's
fixed 5 s. Load was 61 (one, five and fifteen minutes: 60.98, 62.56, 58.24), none of it from this
work. Gate 70.49 s wall. Nothing was pushed and the gate was not rerun.

Not reproduced: the test alone, 30 runs on the same filesystem at load 44 to 58, all passed, the
slowest in 13 ms. A flush on a shared disk waits behind every other writer and the filesystem's
commit, so it has no time bound of its own, and a 5 s bound measured the disk. The test now proves
what it is for (the flush on a dup returns, it does not hang) with a 120 s bound, the kernel's
default `hung_task_timeout_secs`, and a red names the time waited, the load, and the device and
filesystem the file is on. A planted 0 s bound shows the line: "the flush did not return: waited
0.0 s; load 36.42 49.55 54.03 ...; .../device on /dev/nvme1n1p1 (btrfs) mounted at /mnt/nvme-wd".

## FAN-SLEW's second train (ltrain 31, 2026-11-29): stuck call 1's session Lost, and a false "can't be read"

Red in QEMU guest 1 (orion-link), load about 66 to 71, gate 423.20 s wall. Not rerun. Two FAIL lines, both
stuck call 1: "host: the session failed after round 6: Lost" (the last pong 7352 ms before, heartbeat 2 s) and
the paced session's check. Stuck call 1's other checks passed (UDC stayed set, the kept instance was not let go
early, no second offer). The deadline line came at +7630 ms and the release at +10639 ms, where an unloaded
guest shows +2262 ms and +5269 ms: the guest was starved by the host's load, and the judge's lateness extended
the deadline as the HANG-UNDER-LOAD rule says. The poison stanza that runs after it ("udc dummy_udc.0: failed
to start ... -2") passed every check: that line is the kernel fault it provokes on purpose, not this fault.

**The "can't be read" line.** The guest kernel has `CONFIG_SCHED_INFO` (the lander's cached kernel config:
TASKSTATS, TASK_DELAY_ACCT, SCHED_INFO and SCHEDSTATS all `=y`). The line came from a lane given up: when a
call is judged hung its lane is marked stopped, but work queued behind it was not woken. Once the abandoned
call returned, the lane's thread ended, and the queued call waited out its own deadline and was judged by
reading that ended thread's schedstat (`ESRCH`), which said "can't be read". Fixed in
`engine/host/src/contain/lane.rs`: work queued on a lane given up is refused at once (the lane never serves
again), and an unreadable count on a lane given up is not reported as the kernel's. Fail-before:
`a_call_queued_on_a_lane_given_up_is_refused_when_the_lane_is_given_up`, red before ("refused 2.909894653s
after the lane was given up, not at once", at its 3 s deadline), green after.

**The lost session: not reproduced.** The stanza alone on the base tree: unloaded, passed (deadline +2262 ms);
under `CPUQuota=60%` on the guest's own unit, passed; under `CPUQuota=25%`, stuck call 1's deadline came at
+6251 ms as in train 31 and the session lived, but "restart with a control request: the daemon stopped on
SIGTERM" failed (the daemon did not stop inside the unit's 5 s stop bound at a quarter of the CPU), a
different signature. Diagnostics only, from this train on: each paced round says its ping-to-pong time, and a
loss says when bytes last crossed the link each way, the last rounds' times and each UDC's state, so a
recurrence shows whether the link went quiet or only the node did. The Train 15 row stays open.

## Train 15 (ltrain 15, 2026-11-27): stuck call 1, open, not reproduced

The log is the lander's state/15/qemu.log, guest 1, the orion-link stanza at a host load of 74-80.
- Before the stanza began, the daemon's own `usb.function.state` call ran past its 2000 ms deadline, and identity's
  `system.identity.facts` (caller orion) did too.
- The stanza froze the lane threads, the abandoned call returned at guest time 28.137 s, and the rebind began.
- `bind gadget failed` came at 30.141 s, past its deadline. The instance kept across the rebind was let go, the
  host session was Lost at round 24, and UDC was clear for 4085 ms.
- FAIL lines: the paced session; "UDC stayed set"; "the kept instance was never let go early" (stuck call 1); stuck
  call 2's kept instance and offer.
- A later rebind at 34.157 s bound fine. In train 14 the same rebind took 11 ms.

The stanza alone under a CPU quota did not give this signature (below). From this train on, the stanza prints its
timeline, deadline lines, binds and lane-thread states after each stuck call (testing/crates/orion-link-check),
so a recurrence names where it stood.

## Reproduced under a CPU quota (orion-link alone)

`run.sh --only orion-link` as the lander's qemu lane runs it: 6 CPUs, JOBS 8, cargo 4, nice 10. The quota is
CPUQuota on the unit, in % of one CPU (600% is the lane's six cores). No load was added. The logs are
`/mnt/nvme-wd/lemnos/cache/stuckcall/q<quota>.log` on the lander machine.

| quota | result | signature |
|---|---|---|
| 600% | pass | |
| 300% | FAIL (q300.log) | the restart sequence: host session Lost after round 67 (from restart 5), then "the Orion session's round trips went on (0 since the stop)" for restarts 6-10 and kill at Exec, RootPhase and HostStart |
| 300% again | FAIL (q300b.log) | "kill at RootPhase: the start never reached RootPhase". Not starvation: a torn start-trace line (see below) |
| 150% | pass | |
| 75% | pass | |
| 37% | FAIL (q37.log) | stuck calls 1 and 2: bind gadget ok, UDC stayed set, the kept instance was taken up; the host session was Lost after round 77 (call 1) and at round 10 (call 2); FAIL "paced host session: every round trip came back" |
| 18% | FAIL (q18.log) | as at 37%: Lost after round 193 and after round 15 |

## Torn start-trace lines (the 300% again row)

The daemon reached RootPhase in q300b; its trace line was torn by the gadget supervisor's line on the same
standard error, so the check never saw a whole `start trace: <stamp> root phase` line:

    lemnosd: lemnosd: start trace: 89lemnosd-gsuper: running, for daemon pid 363
    lemnosd: .726567 root phase done (the drop included, when asked)

The trace line is written with `write_fmt` to unbuffered standard error, one `write()` per piece, and the forked
supervisor's line lands between them. The same tear failed CI's qemu job on next 718860998255 ("kill at RootPhase")
while the lander's train passed. Torn lines also appear in passing runs (lander trains 1, 5, 7, 13, 14; q300, q37
and q18), where the torn line was not one a check waited for. In q300 the tear is after the first failure (host
session Lost after round 67), so that row stands as its own fault. The fix (one whole line per write) changes the
daemon and is held as a proposal; the check is unchanged.

## A question about the test's premise

Even in passing runs (600%, with the new diagnostics), the deadline line the stanza counts as "the gadget's call
runs past its deadline" is the gadget's own tick (`its tick ran past its 2000 ms deadline`), not the stanza's
`pair_lent` call. The rebind then starts on new lane threads about 3 s after the freeze, while the frozen ones are
still stopped (state t). In train 15 the counted line was the daemon's own `usb.function.state` call. Whether the
stanza counts the right line is a question about the test as well as about the product. The check is unchanged.

## BRIDGE-LINKS-PUMP's first train (ltrain 36, 2026-11-29): a whole-guest 7 s freeze under host load

The gate ran 1262 s at load 55 to 64. The load was the coordinator's own: four agents building and a QEMU
reproduction loop on the gate's cores. Three host tests missed timing bounds (the fan hand-back within 2000 ms,
and two controller cases waiting for control to resume), and the orion-link guest lost its paced host session at
round 86. In the guest log lemnosd's SLOT-TICK trace, written every 20 ms, has nothing from guest time 36.41 to
43.46, while the UDC stayed configured and the last rounds took 10 to 30 ms: the whole guest was not scheduled,
no Lemnos thread was stuck. The session's loss has the same signature as ltrain 27. The fix is the scheduling:
`land.sh` refuses to start while a heavy worker unit or a QEMU guest outside a train runs. The candidate was
gated again alone.


## STUCK-CALL-LINK-LOST (2026-11-29): the guest's console file stops the whole guest

Lander state 46 (stuck call 2, Lost at round 40), 31, 15 and 36 share one signature: the host session hears
nothing for 7 to 15 s while it keeps sending, UDC stays configured, the last rounds took 10 ms, and the host
reports the loss later than its own 6 s idle window and 10 s pong bound allow. So the host session's own loop did
not run either. In 46 the check's release came at +18755 ms instead of about +5250 ms, and the bridge logged
"lemnosd: no answer in time; retrying" twice: its client's timeout firing after the clock jumped. That line is in
reds 15, 31 and 46 and in none of the passing trains 40 to 45. Nothing in Lemnos was stuck: the whole guest stood
still.

Cause: in `--split` and `--only` mode, `testing/qemu/run.sh` sent QEMU's console straight into a file in the
lander's scratch (NVMe btrfs). QEMU writes serial output from the vCPU thread with its big lock held. A write into
a file on a disk the train is loading waits there, and the guest waits with it (the other vCPU stops at the
UART's lock or at the next exit that needs the big lock). The whole-run mode already went through `tee`, a pipe.

Reproduced with an `LD_PRELOAD` shim that makes one write to fd 1 sleep 15 s once the line "stuck call 1: every
lane thread of the daemon stands still" has passed through. Shim on QEMU, run.sh as it was: 3 of 3 FAIL, "the
session failed at round 3: Lost", "bytes last came in 15087/15153/15098 ms before", UDC configured, and the bridge's
two "no answer in time" lines. A full pipe is not this: a console reader that stopped reading for 15 s, with the pipe
cut to one page, gave a pass (only the check's printing thread waited).

Fix: the console goes through a pipe (`| cat > console-N.log`, in a subshell so QEMU's status is the one waited
for). When the file write stalls, `cat` waits and the pipe fills, QEMU holds the byte and tries again, and the guest
runs on. The same shim on `cat`: 4 of 4 pass, the 15 s block confirmed each time; a plain run passes as well.
`run-crash.sh` also writes its console straight into a file. It times nothing, so it is left as it is.

Known residual: the fix removes the disk stall only. A guest-wide stall from CPU starvation alone (QEMU's
threads not scheduled for seconds) still stops the lanes, the bridge and the host session together and fails
this check the same way. Accepted as it is; the off-hook run_delay diagnostic tells the two apart.

## TAIL-CONSOLE-STAMP (train t49, 2026-11-29): a backed-up console aged the link's stamps

Red: "FAIL tail: no silence over 2 s on the link for 90 s after the held-pair restart (first: +48 s: orion pong
10656 ms, tcp echo 229 ms)". The daemon's start trace (a SLOT-TICK every 20 ms, stamped by the daemon) ran on
across the gap, the Orion session's ping numbers went on at their pace, and the next second read "orion pong 0 ms".
The link carried traffic; the check's stamps stopped.

Cause: the check's reader threads (the host session's lines, the daemon's, the bridge's, the network peer's) wrote
each line to the console before they stamped and kept it, and the stand-in service manager said its lines while it
held its store's lock. When the host reads the guest's console slowly (the machine busy), the pipe fills, the guest's
serial port backs up and its console writers wait. A reader that waited there took its stamps late, by as long as the
console was backed up, and the tail watch read a stale pong when it sampled before the host reader got the console.
Which thread got the console first after a backup decides it, so one long backup can pass (seen once) while a
console that drains in bursts, as under load, fails.

Fail-before (run.sh `LINK_CHECK_CONSOLE_STALL=5:20:12`, the guest's `cat` stopped 20 s from the watch's +5 s, then
12 times 0.1 s on and 3 s stopped; `LINK_CHECK_TAIL_SECS=70`, one restart, no kills): "FAIL tail: ... (first: +22 s:
orion pong 4721 ms, tcp echo 225 ms)" with "orion ping sent 0 ms" in the same line and the daemon's ticks continuous
(largest step 160 ms) across it: t49's signature. The same stall with one 30 s stop and no bursts passed.

Fix: every line from another thread is stamped as it is read, kept, and handed to one printer thread
(`testing/crates/orion-link-check/src/console.rs`); no reader and not the manager waits on the console. The watch
says the console's largest lag (a line's stamp to its print). Pass-after, the same stall: "ok tail: no silence over
2 s ... (first: none; the console's largest lag 4323 ms)", the largest pong age 110 ms.

A real silence still fails: `LINK_CHECK_TAIL_STOP=5:3000` (the check stops its own host session child for 3 s):
"FAIL tail: ... (first: +7 s: orion pong 2079 ms, tcp echo 29 ms; the console's largest lag 4 ms)".

The restart checks' gaps ("carried traffic throughout", 250 ms past the guest's own stall) judge the TCP echoes over
the link and over loopback, stamped on threads that print nothing. Forced the same way
(`LINK_CHECK_CONSOLE_STALL=restarts:35:10`, 30 restarts) on the code before the fix: all 30 pass, longest gaps under
100 ms, while the Orion session's reported (not judged) longest stall read 11549 ms, the stale stamps again. After the
fix: all pass, that stall 691 ms. They had no blind spot of their own.
