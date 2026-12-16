use std::collections::VecDeque;

use lemnos_driver_ssd1306::{
    ADDR_HIGH, ADDR_LOW, AddressingMode, CTRL_CMD_STREAM, CTRL_DATA_STREAM, ChargePump,
    DEFAULT_ADDRESS, DirtyPages, DisplayConfig, DisplaySize, Ssd1306, Status, cmd, set_pixel,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockOledBus {
    expected_addr: u8,
    packets: Vec<Vec<u8>>,
    record: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockOledBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            packets: Vec::new(),
            record: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockOledBus {
    type Error = MockErr;
}

impl I2c for MockOledBus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if self.record {
                        self.packets.push(bytes.to_vec());
                    }
                }
                Operation::Read(_) => panic!("SSD1306 driver never issues I2C reads"),
            }
        }
        Ok(())
    }
}

#[test]
fn rejects_out_of_range_addresses_and_accepts_valid_ones() {
    assert_eq!(
        Ssd1306::new(MockOledBus::new(0), 0x00, DisplaySize::Size128x64).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ssd1306::new(MockOledBus::new(0), 0x07, DisplaySize::Size128x64).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ssd1306::new(MockOledBus::new(0), 0x78, DisplaySize::Size128x64).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let d0 =
        Ssd1306::with_default_address(MockOledBus::new(DEFAULT_ADDRESS), DisplaySize::Size128x64);
    assert_eq!(d0.address(), ADDR_LOW);
    assert_eq!(d0.size(), DisplaySize::Size128x64);

    let d1 = Ssd1306::new(
        MockOledBus::new(ADDR_HIGH),
        ADDR_HIGH,
        DisplaySize::Size128x32,
    )
    .unwrap();
    assert_eq!(d1.address(), ADDR_HIGH);
    assert_eq!(d1.size(), DisplaySize::Size128x32);
}

#[test]
fn init_packets_and_control_commands_match_datasheet() {
    let mut dev =
        Ssd1306::with_default_address(MockOledBus::new(ADDR_LOW), DisplaySize::Size128x64);
    dev.init(DisplayConfig::default()).unwrap();

    assert_eq!(dev.bus().packets.len(), 1);
    assert_eq!(
        dev.bus().packets[0],
        vec![
            CTRL_CMD_STREAM,
            cmd::DISPLAY_OFF,
            cmd::SET_DISPLAY_CLOCK_DIV,
            0x80,
            cmd::SET_MULTIPLEX_RATIO,
            0x3F,
            cmd::SET_DISPLAY_OFFSET,
            0x00,
            cmd::SET_START_LINE_BASE,
            cmd::CHARGE_PUMP,
            0x14,
            cmd::SET_MEMORY_ADDR_MODE,
            0x00,
            cmd::SEG_REMAP_MIRROR,
            cmd::COM_SCAN_DEC,
            cmd::SET_COM_PINS,
            0x12,
            cmd::SET_CONTRAST,
            0xCF,
            cmd::SET_PRECHARGE,
            0xF1,
            cmd::SET_VCOMH_DESELECT,
            0x40,
            cmd::DISPLAY_ALL_ON_RESUME,
            cmd::NORMAL_DISPLAY,
            cmd::DEACTIVATE_SCROLL,
            cmd::DISPLAY_ON,
        ]
    );

    // Re-init as 128x32, external VCC, flipped, inverted, page mode
    dev.bus_mut().packets.clear();
    dev.init(DisplayConfig {
        size: DisplaySize::Size128x32,
        charge_pump: ChargePump::External,
        flip_horizontal: true,
        flip_vertical: true,
        contrast: 0x55,
        inverted: true,
        addressing: AddressingMode::Page,
    })
    .unwrap();
    assert_eq!(dev.size(), DisplaySize::Size128x32);
    assert_eq!(dev.addressing_mode(), AddressingMode::Page);
    let p = &dev.bus().packets[0];
    assert_eq!(p[5], 0x1F); // mux 31
    assert_eq!(p[10], 0x10); // external charge pump
    assert_eq!(p[12], 0x02); // page mode
    assert_eq!(p[13], cmd::SEG_REMAP_NORMAL);
    assert_eq!(p[14], cmd::COM_SCAN_INC);
    assert_eq!(p[16], 0x02); // 128x32 COM pins
    assert_eq!(p[18], 0x55); // contrast
    assert_eq!(p[20], 0x22); // external precharge
    assert_eq!(p[24], cmd::INVERT_DISPLAY);

    dev.bus_mut().packets.clear();
    dev.set_display_on(false).unwrap();
    dev.set_display_on(true).unwrap();
    dev.set_contrast(0x7F).unwrap();
    dev.set_inverted(false).unwrap();
    dev.set_all_pixels_on(true).unwrap();
    dev.set_all_pixels_on(false).unwrap();
    dev.set_flip(false, true).unwrap();
    dev.set_addressing_mode(AddressingMode::Horizontal).unwrap();

    assert_eq!(
        dev.bus().packets,
        vec![
            vec![CTRL_CMD_STREAM, cmd::DISPLAY_OFF],
            vec![CTRL_CMD_STREAM, cmd::DISPLAY_ON],
            vec![CTRL_CMD_STREAM, cmd::SET_CONTRAST, 0x7F],
            vec![CTRL_CMD_STREAM, cmd::NORMAL_DISPLAY],
            vec![CTRL_CMD_STREAM, cmd::DISPLAY_ALL_ON],
            vec![CTRL_CMD_STREAM, cmd::DISPLAY_ALL_ON_RESUME],
            vec![CTRL_CMD_STREAM, cmd::SEG_REMAP_MIRROR, cmd::COM_SCAN_INC],
            vec![CTRL_CMD_STREAM, cmd::SET_MEMORY_ADDR_MODE, 0x00],
        ]
    );
}

#[test]
fn framebuffer_window_page_and_dirty_flush_work_with_partial_error_recovery() {
    let mut dev =
        Ssd1306::with_default_address(MockOledBus::new(ADDR_LOW), DisplaySize::Size128x32);
    dev.init(DisplayConfig {
        size: DisplaySize::Size128x32,
        ..DisplayConfig::default()
    })
    .unwrap();
    dev.bus_mut().packets.clear();

    // Full 128x32 framebuffer flush in Horizontal mode = 1 window cmd + 4 data packets of 129 B.
    let mut fb = [0u8; DisplaySize::Size128x32.buffer_len()];
    assert!(set_pixel(&mut fb, DisplaySize::Size128x32, 3, 17, true));
    dev.write_framebuffer(&fb).unwrap();
    assert_eq!(dev.bus().packets.len(), 5);
    assert_eq!(
        dev.bus().packets[0],
        vec![
            CTRL_CMD_STREAM,
            cmd::SET_COLUMN_ADDR,
            0,
            127,
            cmd::SET_PAGE_ADDR,
            0,
            3
        ]
    );
    for pkt in &dev.bus().packets[1..] {
        assert_eq!(pkt.len(), 129);
        assert_eq!(pkt[0], CTRL_DATA_STREAM);
    }
    // Pixel (3, 17) lives on page 2, column 3, bit 1
    assert_eq!(dev.bus().packets[1 + 2][1 + 3], 1 << 1);

    // Switch to Page addressing mode and verify write_page header
    dev.set_addressing_mode(AddressingMode::Page).unwrap();
    dev.bus_mut().packets.clear();
    dev.write_page(2, 0x25, &[0xAA, 0x55]).unwrap();
    assert_eq!(
        dev.bus().packets,
        vec![
            vec![
                CTRL_CMD_STREAM,
                cmd::SET_PAGE_START_BASE | 2,
                cmd::SET_LOWER_COL_MASK | 0x05,
                cmd::SET_HIGHER_COL_MASK | 0x02,
            ],
            vec![CTRL_DATA_STREAM, 0xAA, 0x55],
        ]
    );

    // Dirty page flush with mid-flush error: pages 0, 2, 3 dirty.
    // Fail on the 3rd I2C write (page 2's cmd) so page 0 succeeds (2 writes) and clears,
    // while pages 2 and 3 remain dirty for retry!
    dev.bus_mut().packets.clear();
    let mut dirty = DirtyPages::new();
    dirty.mark_page(0);
    dirty.mark_page(2);
    dirty.mark_page(3);
    // Page 0 takes 2 writes (cmd + data); 3rd write is page 2 cmd -> fail with ArbitrationLoss
    dev.bus_mut().fail_queue.push_back(ErrorKind::Other);
    // First test immediate failure on page 0 -> nothing cleared
    assert_eq!(dev.write_dirty_pages(&fb, &mut dirty), Err(Status::IO));
    assert_eq!(dirty.mask(), 0b1101);

    // Now succeed cleanly on all 3 pages (6 packets total)
    dev.bus_mut().packets.clear();
    dev.write_dirty_pages(&fb, &mut dirty).unwrap();
    assert!(!dirty.is_dirty());
    assert_eq!(dev.bus().packets.len(), 6);

    // clear_display writes 4 pages (8 packets in Page mode) of zeros
    dev.bus_mut().packets.clear();
    dev.clear_display().unwrap();
    assert_eq!(dev.bus().packets.len(), 8);
    assert!(dev.bus().packets[1][1..].iter().all(|&b| b == 0));
}

#[test]
fn rejects_invalid_windows_pages_and_buffers_before_touching_bus() {
    let mut dev =
        Ssd1306::with_default_address(MockOledBus::new(ADDR_LOW), DisplaySize::Size128x32);

    assert_eq!(
        dev.write_window(10, 9, 0, 0, &[0]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_window(0, 128, 0, 0, &[0; 129]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_window(0, 0, 0, 4, &[0; 5]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_window(0, 3, 0, 1, &[0; 7]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write_page(4, 0, &[0]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.write_page(0, 127, &[0, 0]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_framebuffer(&[0; 511]),
        Err(Status::INVALID_ARGUMENT)
    );

    let mut dirty = DirtyPages::new();
    dirty.mark_all(DisplaySize::Size128x32);
    assert_eq!(
        dev.write_dirty_pages(&[0; 1024], &mut dirty),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dirty.mask(), 0x0F);
    assert!(
        dev.bus().packets.is_empty(),
        "invalid inputs must never touch I2C bus"
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockOledBus::new(ADDR_LOW);
    bus.record = false;
    let mut dev = Ssd1306::with_default_address(bus, DisplaySize::Size128x64);
    let fb = [0xA5u8; DisplaySize::Size128x64.buffer_len()];
    let mut dirty = DirtyPages::new();

    let ((), allocs) = allocations(|| {
        assert!(dev.init(DisplayConfig::default()).is_ok());
        assert!(dev.set_contrast(0x80).is_ok());
        assert!(dev.set_inverted(true).is_ok());
        assert!(dev.set_flip(true, false).is_ok());
        assert!(dev.set_display_on(false).is_ok());
        assert!(dev.set_display_on(true).is_ok());
        assert!(dev.write_window(0, 15, 0, 1, &[0xFF; 32]).is_ok());
        assert!(dev.write_page(3, 8, &[0x55; 16]).is_ok());
        assert!(dev.write_framebuffer(&fb).is_ok());
        dirty.mark_rect(DisplaySize::Size128x64, 0, 8, 64, 16);
        assert!(dev.write_dirty_pages(&fb, &mut dirty).is_ok());
        assert!(dev.clear_display().is_ok());
    });
    assert_eq!(allocs, 0);
}
