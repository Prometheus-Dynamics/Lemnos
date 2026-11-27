//! Command/data bus: a serial interface that separates 8-bit commands from data payloads.
//!
//! Many controllers take an 8-bit command byte followed by zero or more parameter or bulk data
//! bytes, distinguished by a separate data/command line (4-wire SPI) or an in-band prefix bit.
//! [`CommandBus`] models that split without allocation or knowledge of what the controller is.
//! [`SpiCommandBus`] implements it over any embedded-hal 1.0 [`SpiDevice`] and [`OutputPin`].

use crate::{ErrorKind, HalError};
use core::fmt;
use embedded_hal::digital::OutputPin;
use embedded_hal::spi::SpiDevice;

/// A bus that sends 8-bit commands and separate data payloads.
pub trait CommandBus {
    /// Bus or control-line error.
    type Error: HalError;

    /// Sends one `command` byte followed by its parameter bytes (`data`, which may be empty).
    fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error>;

    /// Sends raw `data` bytes in data mode, continuing a bulk payload stream after a command.
    fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error>;
}

impl<B: CommandBus + ?Sized> CommandBus for &mut B {
    type Error = B::Error;

    fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error> {
        (**self).write_command(command, data)
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        (**self).write_data(data)
    }
}

/// The error of a 4-wire SPI + data/command transfer.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpiCommandError<S, D> {
    /// The SPI transfer failed.
    Spi {
        /// Portable classification of the SPI error.
        kind: ErrorKind,
        /// The SPI device's own error.
        error: S,
    },
    /// Driving the data/command pin failed.
    Pin {
        /// Portable classification of the pin error.
        kind: ErrorKind,
        /// The pin's own error.
        error: D,
    },
}

impl<S, D> SpiCommandError<S, D> {
    fn spi(error: S) -> Self
    where
        S: embedded_hal::spi::Error,
    {
        Self::Spi {
            kind: ErrorKind::from_spi(error.kind()),
            error,
        }
    }

    fn pin(error: D) -> Self
    where
        D: embedded_hal::digital::Error,
    {
        Self::Pin {
            kind: ErrorKind::from_digital(error.kind()),
            error,
        }
    }
}

impl<S: fmt::Debug, D: fmt::Debug> HalError for SpiCommandError<S, D> {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Spi { kind, .. } | Self::Pin { kind, .. } => *kind,
        }
    }
}

impl<S: fmt::Debug, D: fmt::Debug> fmt::Display for SpiCommandError<S, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spi { kind, error } => write!(f, "command bus SPI {kind}: {error:?}"),
            Self::Pin { kind, error } => write!(f, "command bus D/C pin {kind}: {error:?}"),
        }
    }
}

impl<S: fmt::Debug, D: fmt::Debug> core::error::Error for SpiCommandError<S, D> {}

/// A 4-wire SPI command/data bus: chip select is managed by `SPI`, and `DC` selects command
/// (low) or data (high) before each transfer.
///
/// Using [`SpiDevice`] guarantees that the SPI shift register is flushed and chip select is
/// deasserted before `DC` changes level between the command byte and any data bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiCommandBus<SPI, DC> {
    spi: SPI,
    dc: DC,
    /// Last driven D/C state (`Some(true)` = data, `Some(false)` = command, `None` = unknown).
    /// Avoids redundant pin writes across consecutive `write_data` chunks during streaming blits;
    /// cleared on any error or mutable pin access.
    dc_data: Option<bool>,
}

impl<SPI, DC> SpiCommandBus<SPI, DC> {
    /// Wraps an SPI device and its data/command output pin (low = command, high = data).
    pub const fn new(spi: SPI, dc: DC) -> Self {
        Self {
            spi,
            dc,
            dc_data: None,
        }
    }

    /// The underlying SPI device.
    pub fn spi(&self) -> &SPI {
        &self.spi
    }

    /// The underlying SPI device, mutably.
    pub fn spi_mut(&mut self) -> &mut SPI {
        &mut self.spi
    }

    /// The data/command pin.
    pub fn dc(&self) -> &DC {
        &self.dc
    }

    /// The data/command pin, mutably (invalidates cached D/C state).
    pub fn dc_mut(&mut self) -> &mut DC {
        self.dc_data = None;
        &mut self.dc
    }

    /// Gives the SPI device and data/command pin back.
    pub fn release(self) -> (SPI, DC) {
        (self.spi, self.dc)
    }

    #[inline]
    fn set_dc<S>(&mut self, data_mode: bool) -> Result<(), SpiCommandError<S, DC::Error>>
    where
        DC: OutputPin,
    {
        if self.dc_data == Some(data_mode) {
            return Ok(());
        }
        let res = if data_mode {
            self.dc.set_high()
        } else {
            self.dc.set_low()
        };
        if let Err(err) = res {
            self.dc_data = None;
            return Err(SpiCommandError::pin(err));
        }
        self.dc_data = Some(data_mode);
        Ok(())
    }
}

impl<SPI: SpiDevice, DC: OutputPin> CommandBus for SpiCommandBus<SPI, DC> {
    type Error = SpiCommandError<SPI::Error, DC::Error>;

    fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error> {
        self.set_dc(false)?;
        if let Err(err) = self.spi.write(&[command]) {
            self.dc_data = None;
            return Err(SpiCommandError::spi(err));
        }
        if !data.is_empty() {
            self.set_dc(true)?;
            if let Err(err) = self.spi.write(data) {
                self.dc_data = None;
                return Err(SpiCommandError::spi(err));
            }
        }
        Ok(())
    }

    #[inline]
    fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        if data.is_empty() {
            return Ok(());
        }
        self.set_dc(true)?;
        if let Err(err) = self.spi.write(data) {
            self.dc_data = None;
            return Err(SpiCommandError::spi(err));
        }
        Ok(())
    }
}

/// A 4-wire SPI command/data bus over an async [`embedded_hal_async::spi::SpiDevice`] and a
/// blocking [`OutputPin`] (`DC`).
///
/// Using [`embedded_hal_async::spi::SpiDevice`] guarantees that the DMA/SPI transfer finishes and
/// chip select is deasserted before `DC` changes level between the command byte and any data
/// bytes. Kept distinct from [`SpiCommandBus`] so callers enabling `feature = "async"` never hit
/// method-name ambiguity when an underlying SPI type implements both blocking and async traits.
#[cfg(feature = "async")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncSpiCommandBus<SPI, DC> {
    spi: SPI,
    dc: DC,
    /// Last driven D/C state; skips redundant pin writes across consecutive DMA `write_data`
    /// chunks and clears on any error or mutable pin access.
    dc_data: Option<bool>,
}

#[cfg(feature = "async")]
impl<SPI, DC> AsyncSpiCommandBus<SPI, DC> {
    /// Wraps an async SPI device and its data/command output pin (low = command, high = data).
    pub const fn new(spi: SPI, dc: DC) -> Self {
        Self {
            spi,
            dc,
            dc_data: None,
        }
    }

    /// The underlying async SPI device.
    pub fn spi(&self) -> &SPI {
        &self.spi
    }

    /// The underlying async SPI device, mutably.
    pub fn spi_mut(&mut self) -> &mut SPI {
        &mut self.spi
    }

    /// The data/command pin.
    pub fn dc(&self) -> &DC {
        &self.dc
    }

    /// The data/command pin, mutably (invalidates cached D/C state).
    pub fn dc_mut(&mut self) -> &mut DC {
        self.dc_data = None;
        &mut self.dc
    }

    /// Gives the SPI device and data/command pin back.
    pub fn release(self) -> (SPI, DC) {
        (self.spi, self.dc)
    }

    #[inline]
    fn set_dc<S>(&mut self, data_mode: bool) -> Result<(), SpiCommandError<S, DC::Error>>
    where
        DC: OutputPin,
    {
        if self.dc_data == Some(data_mode) {
            return Ok(());
        }
        let res = if data_mode {
            self.dc.set_high()
        } else {
            self.dc.set_low()
        };
        if let Err(err) = res {
            self.dc_data = None;
            return Err(SpiCommandError::pin(err));
        }
        self.dc_data = Some(data_mode);
        Ok(())
    }
}

/// The async twin of [`CommandBus`], for `embedded-hal-async` DMA / interrupt-driven buses.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncCommandBus {
    /// Bus or control-line error.
    type Error: HalError;

    /// Sends one `command` byte followed by its parameter bytes (`data`, which may be empty).
    async fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error>;

    /// Sends raw `data` bytes in data mode, continuing a bulk payload stream after a command.
    async fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error>;
}

#[cfg(feature = "async")]
impl<B: AsyncCommandBus + ?Sized> AsyncCommandBus for &mut B {
    type Error = B::Error;

    async fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error> {
        (**self).write_command(command, data).await
    }

    async fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        (**self).write_data(data).await
    }
}

#[cfg(feature = "async")]
impl<SPI: embedded_hal_async::spi::SpiDevice, DC: OutputPin> AsyncCommandBus
    for AsyncSpiCommandBus<SPI, DC>
{
    type Error = SpiCommandError<SPI::Error, DC::Error>;

    async fn write_command(&mut self, command: u8, data: &[u8]) -> Result<(), Self::Error> {
        self.set_dc(false)?;
        if let Err(err) = self.spi.write(&[command]).await {
            self.dc_data = None;
            return Err(SpiCommandError::spi(err));
        }
        if !data.is_empty() {
            self.set_dc(true)?;
            if let Err(err) = self.spi.write(data).await {
                self.dc_data = None;
                return Err(SpiCommandError::spi(err));
            }
        }
        Ok(())
    }

    #[inline]
    async fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        if data.is_empty() {
            return Ok(());
        }
        self.set_dc(true)?;
        if let Err(err) = self.spi.write(data).await {
            self.dc_data = None;
            return Err(SpiCommandError::spi(err));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use crate::mock::{CommandRecord, MockCommandBus};
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use embedded_hal::digital::{ErrorType as PinErrorType, OutputPin};
    use embedded_hal::spi::{ErrorType as SpiErrorType, Operation as SpiOperation, SpiDevice};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Dc(bool),
        Write(Vec<u8>),
    }

    #[derive(Default)]
    struct SharedLog {
        events: Vec<Event>,
        spi_fail: Option<ErrorKind>,
        dc_fail: Option<ErrorKind>,
    }

    #[derive(Clone)]
    struct RecordingSpi(Rc<RefCell<SharedLog>>);

    #[derive(Clone)]
    struct RecordingDc(Rc<RefCell<SharedLog>>);

    impl SpiErrorType for RecordingSpi {
        type Error = ErrorKind;
    }

    impl SpiDevice for RecordingSpi {
        fn transaction(
            &mut self,
            operations: &mut [SpiOperation<'_, u8>],
        ) -> Result<(), ErrorKind> {
            let mut log = self.0.borrow_mut();
            if let Some(kind) = log.spi_fail.take() {
                return Err(kind);
            }
            for op in operations {
                if let SpiOperation::Write(bytes) = op {
                    log.events.push(Event::Write(bytes.to_vec()));
                }
            }
            Ok(())
        }
    }

    impl PinErrorType for RecordingDc {
        type Error = ErrorKind;
    }

    impl OutputPin for RecordingDc {
        fn set_low(&mut self) -> Result<(), ErrorKind> {
            let mut log = self.0.borrow_mut();
            if let Some(kind) = log.dc_fail.take() {
                return Err(kind);
            }
            log.events.push(Event::Dc(false));
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), ErrorKind> {
            let mut log = self.0.borrow_mut();
            if let Some(kind) = log.dc_fail.take() {
                return Err(kind);
            }
            log.events.push(Event::Dc(true));
            Ok(())
        }
    }

    fn recording_bus() -> (
        SpiCommandBus<RecordingSpi, RecordingDc>,
        Rc<RefCell<SharedLog>>,
    ) {
        let log = Rc::new(RefCell::new(SharedLog::default()));
        let bus = SpiCommandBus::new(RecordingSpi(log.clone()), RecordingDc(log.clone()));
        (bus, log)
    }

    #[test]
    fn drives_dc_low_for_command_and_high_for_data_in_order() {
        let (mut bus, log) = recording_bus();
        bus.write_command(0x36, &[0x60]).unwrap();
        bus.write_command(0x2c, &[]).unwrap();
        bus.write_data(&[0xf8, 0x00, 0x07, 0xe0]).unwrap();
        // Consecutive data chunks skip redundant DC writes on the streaming hot path.
        bus.write_data(&[0x00, 0x1f]).unwrap();

        assert_eq!(
            log.borrow().events,
            vec![
                Event::Dc(false),
                Event::Write(vec![0x36]),
                Event::Dc(true),
                Event::Write(vec![0x60]),
                Event::Dc(false),
                Event::Write(vec![0x2c]),
                Event::Dc(true),
                Event::Write(vec![0xf8, 0x00, 0x07, 0xe0]),
                Event::Write(vec![0x00, 0x1f]),
            ]
        );
    }

    #[test]
    fn empty_data_write_is_a_noop() {
        let (mut bus, log) = recording_bus();
        bus.write_data(&[]).unwrap();
        assert!(log.borrow().events.is_empty());
    }

    #[test]
    fn classifies_spi_and_pin_errors() {
        let (mut bus, log) = recording_bus();

        log.borrow_mut().spi_fail = Some(ErrorKind::Overrun);
        let err = bus.write_command(0x01, &[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Overrun);
        assert!(matches!(err, SpiCommandError::Spi { .. }));

        log.borrow_mut().dc_fail = Some(ErrorKind::Failed);
        let err = bus.write_data(&[1, 2]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Failed);
        assert!(matches!(err, SpiCommandError::Pin { .. }));
    }

    #[test]
    fn mut_ref_and_mock_command_bus_forward_records() {
        fn send_via<B: CommandBus>(mut bus: B) -> Result<(), B::Error> {
            bus.write_command(0x3a, &[0x55])?;
            bus.write_data(&[0xaa, 0xbb])
        }

        let mut mock = MockCommandBus::new();
        send_via(&mut mock).unwrap();
        assert_eq!(
            mock.records(),
            vec![
                CommandRecord::Command(0x3a, vec![0x55]),
                CommandRecord::Data(vec![0xaa, 0xbb]),
            ]
        );
        mock.fail_next(ErrorKind::Timeout);
        assert_eq!(
            CommandBus::write_command(&mut mock, 0x11, &[]),
            Err(ErrorKind::Timeout)
        );
    }

    #[cfg(feature = "async")]
    impl embedded_hal_async::spi::SpiDevice for RecordingSpi {
        async fn transaction(
            &mut self,
            operations: &mut [SpiOperation<'_, u8>],
        ) -> Result<(), ErrorKind> {
            SpiDevice::transaction(self, operations)
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_spi_command_bus_drives_dc_and_data_in_order() {
        use crate::asynch::Blocking;
        use crate::mock::block_on;
        use core::future::Future;

        let log = Rc::new(RefCell::new(SharedLog::default()));
        let mut bus = AsyncSpiCommandBus::new(RecordingSpi(log.clone()), RecordingDc(log.clone()));
        block_on(async {
            bus.write_command(0x36, &[0x60]).await.unwrap();
            bus.write_command(0x2c, &[]).await.unwrap();
            bus.write_data(&[]).await.unwrap();
            bus.write_data(&[0xf8, 0x00]).await.unwrap();
            // Consecutive DMA data chunks skip redundant DC writes.
            bus.write_data(&[0x07, 0xe0]).await.unwrap();
        });
        assert_eq!(
            log.borrow().events,
            vec![
                Event::Dc(false),
                Event::Write(vec![0x36]),
                Event::Dc(true),
                Event::Write(vec![0x60]),
                Event::Dc(false),
                Event::Write(vec![0x2c]),
                Event::Dc(true),
                Event::Write(vec![0xf8, 0x00]),
                Event::Write(vec![0x07, 0xe0]),
            ]
        );

        let mut mock = MockCommandBus::new().with_pending_polls(2);
        let mut polls = 0u32;
        {
            let mut fut = core::pin::pin!(AsyncCommandBus::write_data(&mut mock, &[1, 2, 3, 4]));
            let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
            while fut.as_mut().poll(&mut cx).is_pending() {
                polls += 1;
            }
        }
        assert_eq!(polls, 2);

        let mut wrapped = Blocking::new(MockCommandBus::new());
        block_on(AsyncCommandBus::write_command(&mut wrapped, 0x11, &[])).unwrap();
        assert_eq!(
            wrapped.into_inner().records(),
            vec![CommandRecord::Command(0x11, vec![])]
        );
    }
}
