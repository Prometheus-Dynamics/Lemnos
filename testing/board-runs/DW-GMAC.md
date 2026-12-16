# DW-GMAC board check: the Ethernet MAC and its PHY

Status: **untested on hardware** (untested on board).

Host verification passed in `drivers/dw-gmac` (`cargo test -p lemnos-driver-dw-gmac`: 12 tests
against a model of the MAC, its DMA engine walking the driver's descriptors in the hal's DMA
memory double, and a Clause 22 PHY driven by `lemnos-driver-mdio-phy` over the driver's MDIO
master; the zero-allocation frame path included) and `cargo check -p lemnos-driver-dw-gmac
--target riscv32imafc-unknown-none-elf`.

The board it is for: the ESP32-P4 board with the RMII PHY (HeliOS's
`devices/boards/esp32-p4-wifi6-poe-eth`). Its board files do not name the PHY, and the maker's
pages could not be read from this machine, so the PHY is read from the board: `Gmac::init`
returns the PHY's `PHYSID1`/`PHYSID2`. An IC+ IP101 reads `0x0243`/`0x0c5x`, and the
`ip101` driver can then replace the generic `mdio-phy` one. The ESP32 family's EMAC uses enhanced
descriptors (`Descriptors::Enhanced`).

## Steps for the board session

1. HeliOS brings up the EMAC's clocks and reset, the RMII pins, the 50 MHz reference clock and the
   PHY's reset line, as its board crate's pin map says, then runs `Gmac::init`. Record the PHY's
   identifier and the MDIO address it answered on (`Clause22Phy::scan` finds it).
2. With a cable to a switch, `Gmac::poll` reports the link within three seconds and the speed and
   duplex the switch shows. Unplug and replug ten times: the link follows each time.
3. Under `net-link`'s DHCP client the board takes an address and answers ping from a PC on the same
   switch: 1000 pings, none lost.
4. A 64 MiB transfer each way through the board's TCP path: record the rate and that no frame was
   counted as an error (`link_snapshot().counters`).
5. Pull the reference clock (hold the PHY in reset) while traffic runs, then let it go: `poll`
   answers `TIMED_OUT` while it is away and the link comes back without a reset of the board.
