# USB-CDC board check: the serial port and the network link at once

Status: **untested on hardware** (untested on board).

Host verification passed in `drivers/usb-cdc` (`cargo test -p lemnos-driver-usb-cdc`: 8 tests
against the hal's USB function double, including a DHCP offer through an NTB to a host that plugs
in, and the zero-allocation framing proof) and `cargo check -p lemnos-driver-usb-cdc --target
riscv32imafc-unknown-none-elf` and, with the Espressif toolchain (cargo 1.97.0.0), `cargo +esp check -p lemnos-driver-usb-cdc -p lemnos-mcu
--target xtensa-esp32s3-none-elf -Z build-std=core,alloc`.

## Steps for the board session

1. On the ESP32-S3 boards and the ESP32-P4 board, run `Cdc` over `lemnos-driver-dwc2-device` with
   `net-link`'s `UsbNcmAutoLink`, as the crate's example loop does. Plug into a Linux PC, a Windows
   PC and a macOS PC.
2. Each PC shows one serial port and one network interface with no driver installed. The serial
   port opens at any baud and echoes through the firmware; `Cdc::line_coding` shows what the PC set.
3. Each PC takes an address on the link by DHCP (`10.42.<n>.2/30`), keeps its default route and its
   resolver, and pings the board at `10.42.<n>.1`.
4. The Orion device session runs over the serial port while the network link carries traffic.
5. Unplugging and replugging brings both back without a reset of the board.
