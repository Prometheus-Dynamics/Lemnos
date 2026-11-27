#![allow(dead_code)]

use core::cell::RefCell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::{ErrorType, I2c, Operation};
use std::rc::Rc;

#[derive(Debug)]
struct State {
    address: u8,
    latch: u8,
    external_inputs: u8,
    next_error: Option<ErrorKind>,
    writes: Vec<u8>,
    write_count: usize,
    read_count: usize,
    logging: bool,
    pending_polls: usize,
}

/// Registerless PCF8574 / PCF8574A mock bus modeling 1-byte writes and open-drain reads
/// (`latch & external_inputs`).
#[derive(Debug, Clone)]
pub struct PcfMockI2c {
    state: Rc<RefCell<State>>,
}

impl PcfMockI2c {
    pub fn new(address: u8) -> Self {
        Self {
            state: Rc::new(RefCell::new(State {
                address,
                latch: 0xFF,
                external_inputs: 0xFF,
                next_error: None,
                writes: Vec::new(),
                write_count: 0,
                read_count: 0,
                logging: true,
                pending_polls: 0,
            })),
        }
    }

    pub fn with_pending_polls(self, polls: usize) -> Self {
        self.state.borrow_mut().pending_polls = polls;
        self
    }

    pub fn latch(&self) -> u8 {
        self.state.borrow().latch
    }

    pub fn pin_levels(&self) -> u8 {
        let s = self.state.borrow();
        s.latch & s.external_inputs
    }

    pub fn set_external_inputs(&self, mask: u8) {
        self.state.borrow_mut().external_inputs = mask;
    }

    pub fn fail_next(&self, kind: ErrorKind) {
        self.state.borrow_mut().next_error = Some(kind);
    }

    pub fn writes(&self) -> Vec<u8> {
        self.state.borrow().writes.clone()
    }

    pub fn write_count(&self) -> usize {
        self.state.borrow().write_count
    }

    pub fn read_count(&self) -> usize {
        self.state.borrow().read_count
    }

    pub fn clear_log(&self) {
        let mut s = self.state.borrow_mut();
        s.writes.clear();
        s.write_count = 0;
        s.read_count = 0;
    }

    pub fn set_logging(&self, enable: bool) {
        self.state.borrow_mut().logging = enable;
    }

    fn execute(&self, address: u8, operations: &mut [Operation<'_>]) -> Result<(), ErrorKind> {
        let mut s = self.state.borrow_mut();
        if let Some(err) = s.next_error.take() {
            return Err(err);
        }
        if address != s.address {
            return Err(ErrorKind::Nack);
        }
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    assert_eq!(
                        bytes.len(),
                        1,
                        "PCF8574 writes must be exactly 1 byte, got {}",
                        bytes.len()
                    );
                    s.latch = bytes[0];
                    s.write_count += 1;
                    if s.logging {
                        s.writes.push(bytes[0]);
                    }
                }
                Operation::Read(buf) => {
                    assert_eq!(
                        buf.len(),
                        1,
                        "PCF8574 reads must be exactly 1 byte, got {}",
                        buf.len()
                    );
                    buf[0] = s.latch & s.external_inputs;
                    s.read_count += 1;
                }
            }
        }
        Ok(())
    }
}

impl ErrorType for PcfMockI2c {
    type Error = ErrorKind;
}

impl I2c for PcfMockI2c {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        self.execute(address, operations)
    }
}

struct PendingPolls {
    remaining: usize,
}

impl Future for PendingPolls {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining == 0 {
            Poll::Ready(())
        } else {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

impl lemnos_hal::asynch::i2c::I2c for PcfMockI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        let polls = self.state.borrow().pending_polls;
        PendingPolls { remaining: polls }.await;
        self.execute(address, operations)
    }
}
