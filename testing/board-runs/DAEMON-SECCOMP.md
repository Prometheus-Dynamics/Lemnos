# DAEMON-SECCOMP: the daemon runs under its unit's syscall filter on the board image (run on board #2, 2026-11-28)

This sheet holds the two reads a board run takes on the M2 image once it boots
with the daemon's unit, to show that the unit's `SystemCallFilter` reached the running process.
Board: the CM5 (Raze #2). Both reads are read-only; no lock beyond the run's own is needed, nothing
is changed, and nothing is restarted.

## Hypothesis

On the image as built, `lemnosd` runs as the unit starts it, with the unit's syscall filter in force:
the kernel reports the process in seccomp filter mode, and systemd reports a non-empty filter for the
unit. A process in mode 0 (no seccomp) or 1 (strict), or an empty property, means the image's unit
does not carry the filter `docs/daemon.md` describes, and the run stops there and reports.

## The reads

| Read | Expected | What it shows |
|---|---|---|
| `grep Seccomp: /proc/$(pidof lemnosd)/status` | `Seccomp:	2` | the running daemon is under a seccomp filter (mode 2, filter) |
| `systemctl show lemnosd -p SystemCallFilter` | `SystemCallFilter=` followed by a non-empty list | the unit as loaded carries a syscall filter |

`pidof lemnosd` must name exactly one process; more than one, or none, is reported as found, and
neither read is taken.

## What the PC covers

The daemon's own allowlists and the helper's (`docs/daemon.md`, **Seccomp**) are tested on the PC.
What only the board shows is that the image's unit file applies the unit filter to the process the
image starts.

## Result

Run 2026-11-28 on Raze #2 (serial a317bcbee5226d57), image raze-base-2026.1.0-dev.1406-b94d9b84, read-only, under
`/run/lock/raze-gpu.lock` and `/run/lock/board-gpu.lock`. Nothing was stopped, changed or restarted.

| Read | Seen |
|---|---|
| `grep Seccomp /proc/<MainPID>/status` (MainPID 253, from `systemctl show -p MainPID`) | `Seccomp:	2`, `Seccomp_filters:	20` |
| `systemctl show lemnosd -p SystemCallFilter` | a non-empty list (`_llseek _newselect accept accept4 ...`) |
| `systemctl show lemnosd -p FragmentPath -p DropInPaths` | `/usr/lib/systemd/system/lemnosd.service`; drop-ins `gadget.conf`, `security.conf`, `slots.conf` in `/etc/systemd/system/lemnosd.service.d/` |

**Pass.** The image's unit is the packaging unit with its drop-ins, and its filter reaches the running daemon.

The earlier read-only sweep (2026-11-21, an older image) recorded `Seccomp: 0`. It did not record the unit path or the
drop-ins, so what that image's unit carried is not known. The daemon's code never installs a filter of its own in the
main process (only the gadget helper and its supervisor do), and no setting, including security off, changes the
unit's filter: the mode comes from the unit alone.
