# NETDEV-CAN: CAN controller state over the routing socket

Status: untested on board. The parsing and the item rules are proved by `drivers/linux-netdev`'s unit
tests against kernel answers built byte for byte, and its allocation test. The routing socket is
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
2. The device's health is `ok`, with no "could not be read over the routing socket" reason.
3. A bus brought down (`ip link set <canN> down`, if the bench allows it) reads `STOPPED`, with the
   error counters 0 (the kernel sends none while the interface is down), and reads its state again
   once it is up.
4. The Ethernet, USB and loopback interfaces' descriptions have no `can_*` items; each CAN bus's has
   all four.
