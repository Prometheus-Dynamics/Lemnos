# GPIO-LOOK: the start check reads GPIO lines through the character device

Status: untested on board. The check's rules are proved by `service/devtree`'s tests against a stand-in
line reader (`tests/vbus.rs`, `tests/generate.rs`). The reader itself (`lemnos_linux::look_at_gpio`) is
proved in the QEMU modules run on a gpio-sim chip (`lemnos-module-check`, stock route, the `look:`
lines): a free line reads its pull high and low and is let go, a held line is named by its holder.
What only a board can show is how its own pin controller and its hogs answer.

Seen before the change (round 9, both Raze boards, helios-raze dev.1147 and PV 1521, Lemnos ca72f3a4):
the daemon logged `live tree: [[lines]] gpio:pinctrl-rp1:45: cannot read the GPIO levels from
/sys/kernel/debug/gpio (No such file or directory (os error 2)); run as root`. The kernel has debugfs
built in and not mounted, and the daemon already runs as root.

## What to check

On a Raze with lemnosd at the rev under test, debugfs not mounted:

1. The daemon's start log has no line that names `/sys/kernel/debug` or says `run as root`.
2. The fan line `gpio:pinctrl-rp1:45`, hogged by the overlay, is logged once as a note:
   `live tree note: [[lines]] gpio:pinctrl-rp1:45: boot high by a gpio-hog of the overlay; level not
   readable (owned by <the hog's line name>)`. No warning names the line.
3. The note is logged once per start, and not again while the daemon runs.
4. After the start, the fan line is still held high (the fan runs as before the start), and every
   other `[[lines]]` hold reads as the board file says.
