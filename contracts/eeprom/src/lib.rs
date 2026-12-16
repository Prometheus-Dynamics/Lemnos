//! Generic zero-float, zero-allocation `#![no_std]` byte-addressable EEPROM contract.
//!
//! [`Eeprom`] (and its opt-in `feature = "async"` [`AsyncEeprom`] twin) lets bare-metal
//! firmware read and write non-volatile byte arrays polymorphically across external I2C/SPI
//! EEPROM devices without heap allocation or floating-point arithmetic.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Checks that the byte range `[offset, offset + len)` lies within `0..capacity`
/// without integer overflow.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `offset > capacity` or if `offset + len`
/// overflows `u32` or exceeds `capacity`.
pub const fn check_range(offset: u32, len: usize, capacity: u32) -> Result<()> {
    if offset > capacity {
        return Err(Status::INVALID_ARGUMENT);
    }
    let remaining = capacity - offset;
    if len > (remaining as usize) {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Generic zero-allocation synchronous byte-addressable EEPROM trait.
pub trait Eeprom {
    /// Total addressable EEPROM capacity in bytes.
    fn capacity_bytes(&self) -> u32;

    /// Hardware write page size in bytes.
    fn page_size(&self) -> usize;

    /// Reads `buf.len()` bytes starting at byte `offset`.
    ///
    /// Implementations must validate `offset..offset + buf.len()` against
    /// [`capacity_bytes`](Self::capacity_bytes) before touching hardware and return
    /// `Status::INVALID_ARGUMENT` on out-of-bounds or overflowing ranges.
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()>;

    /// Writes `data` starting at byte `offset`, splitting across hardware page
    /// boundaries as required and waiting for each write cycle to complete.
    ///
    /// Implementations must validate `offset..offset + data.len()` against
    /// [`capacity_bytes`](Self::capacity_bytes) before touching hardware and return
    /// `Status::INVALID_ARGUMENT` on out-of-bounds or overflowing ranges.
    fn write(&mut self, offset: u32, data: &[u8]) -> Result<()>;
}

impl<E: Eeprom + ?Sized> Eeprom for &mut E {
    fn capacity_bytes(&self) -> u32 {
        (**self).capacity_bytes()
    }

    fn page_size(&self) -> usize {
        (**self).page_size()
    }

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        (**self).read(offset, buf)
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        (**self).write(offset, data)
    }
}

/// Async twin of [`Eeprom`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncEeprom {
    /// Total addressable EEPROM capacity in bytes.
    fn capacity_bytes(&self) -> u32;

    /// Hardware write page size in bytes.
    fn page_size(&self) -> usize;

    /// Async counterpart to [`Eeprom::read`].
    async fn read_async(&mut self, offset: u32, buf: &mut [u8]) -> Result<()>;

    /// Async counterpart to [`Eeprom::write`].
    async fn write_async(&mut self, offset: u32, data: &[u8]) -> Result<()>;
}

#[cfg(feature = "async")]
impl<E: AsyncEeprom + ?Sized> AsyncEeprom for &mut E {
    fn capacity_bytes(&self) -> u32 {
        (**self).capacity_bytes()
    }

    fn page_size(&self) -> usize {
        (**self).page_size()
    }

    async fn read_async(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        (**self).read_async(offset, buf).await
    }

    async fn write_async(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        (**self).write_async(offset, data).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyEeprom {
        mem: [u8; 64],
    }

    impl DummyEeprom {
        const fn new() -> Self {
            Self { mem: [0xFF; 64] }
        }
    }

    impl Eeprom for DummyEeprom {
        fn capacity_bytes(&self) -> u32 {
            self.mem.len() as u32
        }

        fn page_size(&self) -> usize {
            16
        }

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
            check_range(offset, buf.len(), self.mem.len() as u32)?;
            let start = offset as usize;
            buf.copy_from_slice(&self.mem[start..start + buf.len()]);
            Ok(())
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
            check_range(offset, data.len(), self.mem.len() as u32)?;
            let start = offset as usize;
            self.mem[start..start + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    #[cfg(feature = "async")]
    impl AsyncEeprom for DummyEeprom {
        fn capacity_bytes(&self) -> u32 {
            self.mem.len() as u32
        }

        fn page_size(&self) -> usize {
            16
        }

        async fn read_async(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
            self.read(offset, buf)
        }

        async fn write_async(&mut self, offset: u32, data: &[u8]) -> Result<()> {
            self.write(offset, data)
        }
    }

    #[test]
    fn check_range_handles_bounds_and_u32_overflow() {
        assert_eq!(check_range(0, 0, 0), Ok(()));
        assert_eq!(check_range(0, 1, 0), Err(Status::INVALID_ARGUMENT));
        assert_eq!(check_range(1, 0, 0), Err(Status::INVALID_ARGUMENT));

        assert_eq!(check_range(0, 4_096, 4_096), Ok(()));
        assert_eq!(check_range(4_096, 0, 4_096), Ok(()));
        assert_eq!(check_range(4_095, 1, 4_096), Ok(()));
        assert_eq!(check_range(4_095, 2, 4_096), Err(Status::INVALID_ARGUMENT));
        assert_eq!(check_range(4_096, 1, 4_096), Err(Status::INVALID_ARGUMENT));
        assert_eq!(check_range(4_097, 0, 4_096), Err(Status::INVALID_ARGUMENT));

        // u32::MAX and usize::MAX overflow cases
        assert_eq!(
            check_range(u32::MAX, 0, 4_096),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            check_range(u32::MAX, 1, 4_096),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(check_range(u32::MAX, 0, u32::MAX), Ok(()));
        assert_eq!(
            check_range(u32::MAX, 1, u32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(check_range(u32::MAX - 10, 10, u32::MAX), Ok(()));
        assert_eq!(
            check_range(u32::MAX - 10, 11, u32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            check_range(0, usize::MAX, 4_096),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            check_range(1, usize::MAX, u32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn dyn_eeprom_and_blanket_mut_ref_work() {
        let mut dev = DummyEeprom::new();
        let mut out = [0u8; 6];
        {
            let mut eeprom: &mut dyn Eeprom = &mut dev;
            assert_eq!(eeprom.capacity_bytes(), 64);
            assert_eq!(eeprom.page_size(), 16);
            assert_eq!(eeprom.write(10, &[1, 2, 3, 4, 5, 6]), Ok(()));
            assert_eq!(eeprom.read(10, &mut out), Ok(()));
            assert_eq!(out, [1, 2, 3, 4, 5, 6]);
            assert_eq!(eeprom.write(60, &[0; 5]), Err(Status::INVALID_ARGUMENT));
            assert_eq!(
                eeprom.read(u32::MAX, &mut out),
                Err(Status::INVALID_ARGUMENT)
            );

            // Exercise blanket `impl<E: Eeprom + ?Sized> Eeprom for &mut E`.
            let nested = &mut eeprom;
            assert_eq!(nested.write(12, &[9, 8]), Ok(()));
            assert_eq!(nested.read(10, &mut out), Ok(()));
            assert_eq!(out, [1, 2, 9, 8, 5, 6]);
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_eeprom_and_blanket_mut_ref_work() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut fut = pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("sync test future returned Pending"),
            }
        }

        async fn drive<E: AsyncEeprom>(mut eeprom: E) {
            assert_eq!(eeprom.capacity_bytes(), 64);
            assert_eq!(eeprom.page_size(), 16);
            assert_eq!(eeprom.write_async(4, &[0xAA, 0xBB, 0xCC]).await, Ok(()));
            let mut buf = [0u8; 3];
            assert_eq!(eeprom.read_async(4, &mut buf).await, Ok(()));
            assert_eq!(buf, [0xAA, 0xBB, 0xCC]);
            assert_eq!(
                eeprom.write_async(63, &[1, 2]).await,
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(
                eeprom.read_async(u32::MAX, &mut buf).await,
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let mut dev = DummyEeprom::new();
        block_on(drive(&mut dev));
        assert_eq!(&dev.mem[4..7], &[0xAA, 0xBB, 0xCC]);
    }
}
