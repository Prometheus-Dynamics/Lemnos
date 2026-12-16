use std::collections::VecDeque;

use lemnos_driver_ms5611::{cmd, crc4};
use lemnos_hal::asynch::i2c::I2c as AsyncI2c;
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};

/// Datasheet worked-example calibration words (`C1..=C6`).
pub const DATASHEET_COEFFS: [u16; 6] = [40_127, 36_924, 23_317, 23_282, 33_464, 28_312];
/// Datasheet worked-example raw D1 pressure ADC count.
pub const DATASHEET_D1: u32 = 9_085_466;
/// Datasheet worked-example raw D2 temperature ADC count.
pub const DATASHEET_D2: u32 = 8_569_150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MockErr(pub ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvertChannel {
    D1,
    D2,
}

/// Builds a valid 8-word MS5611 PROM array with AN520 CRC-4 populated in `prom[7]`.
pub fn prom_with_crc(coeffs: [u16; 6]) -> [u16; 8] {
    let mut prom = [
        0x1234, coeffs[0], coeffs[1], coeffs[2], coeffs[3], coeffs[4], coeffs[5], 0x4500,
    ];
    prom[7] |= crc4(&prom) as u16;
    prom
}

#[derive(Debug)]
pub struct Ms5611MockI2c {
    pub expected_addr: u8,
    pub prom: [u16; 8],
    pub d1: u32,
    pub d2: u32,
    pub commands: Vec<u8>,
    pub record_commands: bool,
    pub fail_queue: VecDeque<ErrorKind>,
    last_convert: Option<ConvertChannel>,
}

impl Ms5611MockI2c {
    pub fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            prom: prom_with_crc(DATASHEET_COEFFS),
            d1: DATASHEET_D1,
            d2: DATASHEET_D2,
            commands: Vec::new(),
            record_commands: true,
            fail_queue: VecDeque::new(),
            last_convert: None,
        }
    }

    fn record(&mut self, byte: u8) {
        if self.record_commands {
            self.commands.push(byte);
        }
    }

    fn run_transaction(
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

        match operations {
            [Operation::Write(bytes)] => {
                assert_eq!(bytes.len(), 1, "MS5611 write commands are single-byte");
                let byte = bytes[0];
                match byte {
                    cmd::RESET => {
                        self.last_convert = None;
                    }
                    0x40 | 0x42 | 0x44 | 0x46 | 0x48 => {
                        self.last_convert = Some(ConvertChannel::D1);
                    }
                    0x50 | 0x52 | 0x54 | 0x56 | 0x58 => {
                        self.last_convert = Some(ConvertChannel::D2);
                    }
                    other => panic!("unknown MS5611 command byte: 0x{other:02X}"),
                }
                self.record(byte);
            }
            [Operation::Write(bytes), Operation::Read(buf)] => {
                assert_eq!(bytes.len(), 1, "MS5611 read commands are single-byte");
                let byte = bytes[0];
                self.record(byte);
                if byte == cmd::ADC_READ {
                    assert_eq!(buf.len(), 3, "MS5611 ADC read is always 3 bytes");
                    let raw = match self.last_convert {
                        Some(ConvertChannel::D1) => self.d1,
                        Some(ConvertChannel::D2) => self.d2,
                        None => 0,
                    };
                    buf[0] = ((raw >> 16) & 0xFF) as u8;
                    buf[1] = ((raw >> 8) & 0xFF) as u8;
                    buf[2] = (raw & 0xFF) as u8;
                } else if (cmd::PROM_READ_BASE..=cmd::PROM_READ_BASE + 14).contains(&byte)
                    && (byte & 1) == 0
                {
                    assert_eq!(buf.len(), 2, "MS5611 PROM read is always 2 bytes");
                    let idx = ((byte - cmd::PROM_READ_BASE) >> 1) as usize;
                    buf.copy_from_slice(&self.prom[idx].to_be_bytes());
                } else {
                    panic!("unknown MS5611 write_read command byte: 0x{byte:02X}");
                }
            }
            _ => panic!("unexpected MS5611 I2C operation sequence"),
        }

        Ok(())
    }
}

impl ErrorType for Ms5611MockI2c {
    type Error = MockErr;
}

impl I2c for Ms5611MockI2c {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.run_transaction(address, operations)
    }
}

impl AsyncI2c for Ms5611MockI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.run_transaction(address, operations)
    }
}
