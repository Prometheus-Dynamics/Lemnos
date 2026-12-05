# USB-IN-STALL: the gadget's stall watch on the reference board

Status: untested on board. The watch's logic is proved by the driver's unit tests
(`drivers/usb-gadget/src/tests.rs`, the `watch` group) and by the QEMU stand-in
(`testing/crates/gadget-check/src/stall.rs`, stanza `in-stall`): a host side that takes the NCM
pair, selects alternate setting 1, sends, and never reads IN. What only the board can show is
whether the real wedge looks to the watch the way the stand-in does.

## What to check

Run on the board with lemnosd on `next` at the rev under test, its gadget with the default
composition (NCM included), the host PC's interface up, and the unit's gadget drop-in at this rev
installed (it adds `AF_INET6` for the probe). Check first that the probe goes out: the log has no
line saying the watch can send no probe.

1. Healthy link, an hour: `lemnosd`'s log has no `IN path stall` line, the gadget's health stays
   `ok`, and `/sys/class/net/<ifname>/statistics/tx_packets` rises by about one every 5 s with the
   link otherwise idle (the probes).
2. Host interface down (`ip link set <host if> down` on the PC, nothing else changed), ten minutes:
   no `IN path stall` line, the gadget is never taken down, the console stays up.
3. The wedge, when it happens (it was seen twice on 2026-11-30 with nothing changed): the log has
   the record (`IN path stall: packets sent N`, `packets received`, `send errors`, `packets dropped
   before sending`, `probes sent`, `controller interrupts between the last two checks`,
   `stalls since the driver started`) followed by the gadget's reason naming the stopped IN path,
   then the PC sees the device go and come back, and the link carries traffic again. No
   `still held` line follows: the gadget is reset with its session kept, so nothing is described
   again. `lemnos-orion` logs that the hold ended and, once configured, offers the link again, and
   Orion's session over the link comes back with no power cycle.
4. Record the interrupt count note from each stall seen: it tells a controller that keeps
   interrupting while nothing moves from one that went silent, which is the next question for the
   wedge's cause.

Nothing in the check needs root on the board beyond what lemnosd already holds; the root-only
controller debugfs stays out.
