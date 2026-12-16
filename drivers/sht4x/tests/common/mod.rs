use std::collections::VecDeque;

use lemnos_driver_sht4x::{cmd, crc8};
use lemnos_hal::asynch::i2c::I2c as AsyncI2c;
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MockErr(pub ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

pub fn encode_words(w0: u16, w1: u16) -> [u8; 6] {
    let b0 = w0.to_be_bytes();
    let b1 = w1.to_be_bytes();
    [b0[0], b0[1], crc8(&b0), b1[0], b1[1], crc8(&b1)]
}

#[derive(Debug)]
pub struct Sht4xMockI2c {
    pub expected_addr: u8,
    pub commands: Vec<u8>,
    pub record_commands: bool,
    pub last_cmd: Option<u8>,
    pub measurement_frame: [u8; 6],
    pub serial_frame: [u8; 6],
    pub corrupt_word0_crc: bool,
    pub corrupt_word1_crc: bool,
    pub fail_queue: VecDeque<ErrorKind>,
}

impl Sht4xMockI2c {
    pub fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            commands: Vec::new(),
            record_commands: true,
            last_cmd: None,
            measurement_frame: encode_words(26_214, 29_360),
            serial_frame: encode_words(0xCAFE, 0xBABE),
            corrupt_word0_crc: false,
            corrupt_word1_crc: false,
            fail_queue: VecDeque::new(),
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
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    assert_eq!(bytes.len(), 1, "SHT4x commands are single-byte");
                    let byte = bytes[0];
                    assert!(
                        matches!(
                            byte,
                            cmd::MEASURE_HIGH
                                | cmd::MEASURE_MEDIUM
                                | cmd::MEASURE_LOW
                                | cmd::READ_SERIAL
                                | cmd::SOFT_RESET
                                | cmd::HEATER_200MW_1S
                                | cmd::HEATER_200MW_100MS
                                | cmd::HEATER_110MW_1S
                                | cmd::HEATER_110MW_100MS
                                | cmd::HEATER_20MW_1S
                                | cmd::HEATER_20MW_100MS
                        ),
                        "unknown SHT4x command byte: 0x{byte:02X}"
                    );
                    self.last_cmd = Some(byte);
                    if self.record_commands {
                        self.commands.push(byte);
                    }
                }
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 6, "SHT4x read frames are always 6 bytes");
                    let mut frame = match self.last_cmd {
                        Some(cmd::READ_SERIAL) => self.serial_frame,
                        Some(
                            cmd::MEASURE_HIGH
                            | cmd::MEASURE_MEDIUM
                            | cmd::MEASURE_LOW
                            | cmd::HEATER_200MW_1S
                            | cmd::HEATER_200MW_100MS
                            | cmd::HEATER_110MW_1S
                            | cmd::HEATER_110MW_100MS
                            | cmd::HEATER_20MW_1S
                            | cmd::HEATER_20MW_100MS,
                        ) => self.measurement_frame,
                        other => panic!("unexpected SHT4x read after command: {other:?}"),
                    };
                    if self.corrupt_word0_crc {
                        frame[2] ^= 0x01;
                    }
                    if self.corrupt_word1_crc {
                        frame[5] ^= 0x80;
                    }
                    buf.copy_from_slice(&frame);
                }
            }
        }
        Ok(())
    }
}

impl ErrorType for Sht4xMockI2c {
    type Error = MockErr;
}

impl I2c for Sht4xMockI2c {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.run_transaction(address, operations)
    }
}

impl AsyncI2c for Sht4xMockI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.run_transaction(address, operations)
    }
}
