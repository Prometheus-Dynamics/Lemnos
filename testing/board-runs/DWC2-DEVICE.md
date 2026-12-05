# DWC2-DEVICE board check: the DWC2 core as a USB device, full and high speed

Status: **untested on hardware** (untested on board).

Host verification passed in `drivers/dwc2-device` (`cargo test -p lemnos-driver-dwc2-device`:
14 tests against a register model of the core, the zero-allocation steady-state proof included)
and `cargo check -p lemnos-driver-dwc2-device --target riscv32imafc-unknown-none-elf` and, with the Espressif toolchain (cargo 1.97.0.0), `cargo +esp check -p lemnos-driver-dwc2-device -p lemnos-mcu
--target xtensa-esp32s3-none-elf -Z build-std=core,alloc`.

The boards it is for: the ESP32-S3 boards (the OTG core at full speed on its internal
transceiver) and the ESP32-P4 board (the high-speed OTG core on its UTMI+ PHY). The firmware brings
up the clocks, resets, PHY and pin routing before `Dwc2::init`; the P4's PHY bring-up is the one
HeliOS's bench firmware ran (`boards/esp32-p4-cv-bench/src/usb_otg_hs.rs` in HeliOS).

## Steps for the board session

1. On each board, `Dwc2::init` returns the core's `GSNPSID` (`0x4f54xxxx`), its endpoint count
   and transmit FIFO count, and the data FIFO's size. Record them.
2. Wrap the port in `lemnos_mcu::usb::Function` with `lemnos-driver-usb-cdc`'s descriptors and
   plug the board into a Linux PC. `lsusb -v` shows the device at high speed on the P4 and full
   speed on the S3, with the high-speed configuration's 512-byte bulk packets on the P4.
3. `dmesg` shows `cdc_acm` and `cdc_ncm` bound with no descriptor complaints.
4. Unplug and replug ten times, and reset the port from the PC (`usbreset`) ten times: the device
   comes back each time and `Function::next_event` reports `Deconfigured` then `Configured`.
5. Throughput: a bulk loop of 64 MiB each way through the serial port at each speed; record the
   rate and that no byte was lost or reordered.
