# NETDEV-CAN: CAN controller state over the routing socket

Status: steps 1 and 4 ran on the SystemCore on 2026-12-05 (package dev.1151, Lemnos afdb5e53), as
the coordinator reported: all five SPI CAN buses read a real state, error-passive (3), TX errors
128, RX 0, bus-off 0, tx/rx packets 0: on a bench with no other node, the no-acknowledge state. The
`can_*` items were on the five CAN buses only. Health then said `ok` in error-passive; from the next
rev it follows the state (step 2 below). Step 2 ran on the SystemCore in round 11 (package aad1ad1b,
Lemnos 67152c12), as the coordinator reported: health was degraded on all five buses with
`error-passive: TX errors 128, no acknowledge seen`. The parsing and the item rules are proved
by `drivers/linux-netdev`'s unit tests against kernel answers built byte for byte, and its allocation
test. The routing socket is
checked against the PC's own kernel (`backends/linux-sys`, `rtnetlink` tests: loopback answered,
a missing name refused with `ENODEV`). What only a board with real CAN controllers can show is that
the state and counters the driver reads are the ones the kernel reports.

Seen before the change (round 9, SystemCore, package 79be7dec, Lemnos ca72f3a4): all five SPI CAN
buses read `can_state` 0 (unknown) with carrier on, because the driver read a sysfs `can_state` file
that mainline Linux does not have. Every other network interface carried `can_*` readings of 0.

## What to check

On the SystemCore with lemnosd at the rev under test:

1. For each CAN bus, `ip -details -statistics link show <canN>` and the driver's reading of the same
   interface (`lemnos-ctl read` or the Orion values topic) taken together: the state matches
   (`ERROR-ACTIVE` reads 1, `ERROR-WARNING` 2, `ERROR-PASSIVE` 3, `BUS-OFF` 4, `STOPPED` 5), the
   error counters match `berr-counter tx N rx N`, and `can_bus_off` matches the `bus-off` count in
   the statistics block.
2. The device's health follows the state, with no "could not be read over the routing socket"
   reason: `ok` in error-active (and sleeping); degraded in error-warning, error-passive, bus-off and
   stopped. On the bench with no other node: `error-passive: TX errors 128, no acknowledge seen; is
   another node on the bus?`
3. A bus brought down (`ip link set <canN> down`, if the bench allows it) reads `STOPPED`, with the
   error counters 0 (the kernel sends none while the interface is down), and reads its state again
   once it is up.
4. The Ethernet, USB and loopback interfaces' descriptions have no `can_*` items; each CAN bus's has
   all four.
