//! MIPI-DSI command bus: DCS short/long writes and BTA reads over a DSI host.
//!
//! A MIPI-DSI host sends 8-bit Display Command Set (DCS) commands with zero, one, or more
//! parameter bytes and reads back short/long responses via Bus Turn-Around (BTA).
//! [`DsiCommandBus`] models that transport without allocation or knowledge of what sits on
//! the other end of the link.

use crate::HalError;

/// MIPI-DSI Data Type: DCS Short Write, 0 parameters.
pub const DT_DCS_SHORT_WRITE_0: u8 = 0x05;

/// MIPI-DSI Data Type: DCS Short Write, 1 parameter.
pub const DT_DCS_SHORT_WRITE_1: u8 = 0x15;

/// MIPI-DSI Data Type: DCS Long Write (command byte plus 2 or more parameters).
pub const DT_DCS_LONG_WRITE: u8 = 0x39;

/// MIPI-DSI Data Type: DCS Read, 0 parameters.
pub const DT_DCS_READ_0: u8 = 0x06;

/// MIPI-DSI Data Type: Set Maximum Return Packet Size.
pub const DT_SET_MAX_RETURN_PACKET_SIZE: u8 = 0x37;

/// Returns the MIPI-DSI packet Data Type for a DCS write carrying `param_len` parameter bytes.
pub const fn dcs_write_data_type(param_len: usize) -> u8 {
    match param_len {
        0 => DT_DCS_SHORT_WRITE_0,
        1 => DT_DCS_SHORT_WRITE_1,
        _ => DT_DCS_LONG_WRITE,
    }
}

/// A MIPI-DSI host link that sends DCS command writes and performs BTA DCS reads.
///
/// The host implementation picks the MIPI-DSI packet framing (short write with 0 or 1 parameter,
/// or long write with 2+ parameters; see [`dcs_write_data_type`]) and handles virtual-channel
/// tagging, ECC/CRC, and Set Maximum Return Packet Size before reads.
pub trait DsiCommandBus {
    /// Host or link error.
    type Error: HalError;

    /// Sends a DCS `command` byte with `params` (0 bytes -> short write 0, 1 byte -> short
    /// write 1, 2+ bytes -> long write).
    fn dcs_write(&mut self, command: u8, params: &[u8]) -> Result<(), Self::Error>;

    /// Issues a DCS read for `command` over BTA and fills `out` with the returned bytes.
    fn dcs_read(&mut self, command: u8, out: &mut [u8]) -> Result<(), Self::Error>;

    /// Convenience helper that reads a single byte for `command`.
    fn dcs_read_u8(&mut self, command: u8) -> Result<u8, Self::Error> {
        let mut byte = [0u8; 1];
        self.dcs_read(command, &mut byte)?;
        Ok(byte[0])
    }
}

impl<B: DsiCommandBus + ?Sized> DsiCommandBus for &mut B {
    type Error = B::Error;

    fn dcs_write(&mut self, command: u8, params: &[u8]) -> Result<(), Self::Error> {
        (**self).dcs_write(command, params)
    }

    fn dcs_read(&mut self, command: u8, out: &mut [u8]) -> Result<(), Self::Error> {
        (**self).dcs_read(command, out)
    }

    fn dcs_read_u8(&mut self, command: u8) -> Result<u8, Self::Error> {
        (**self).dcs_read_u8(command)
    }
}

/// The async twin of [`DsiCommandBus`], for interrupt- or DMA-driven MIPI-DSI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncDsiCommandBus {
    /// Host or link error.
    type Error: HalError;

    /// Sends a DCS `command` byte with `params` asynchronously.
    async fn dcs_write(&mut self, command: u8, params: &[u8]) -> Result<(), Self::Error>;

    /// Issues a DCS BTA read for `command` and fills `out` asynchronously.
    async fn dcs_read(&mut self, command: u8, out: &mut [u8]) -> Result<(), Self::Error>;

    /// Convenience helper that reads a single byte for `command` asynchronously.
    async fn dcs_read_u8(&mut self, command: u8) -> Result<u8, Self::Error> {
        let mut byte = [0u8; 1];
        self.dcs_read(command, &mut byte).await?;
        Ok(byte[0])
    }
}

#[cfg(feature = "async")]
impl<B: AsyncDsiCommandBus + ?Sized> AsyncDsiCommandBus for &mut B {
    type Error = B::Error;

    async fn dcs_write(&mut self, command: u8, params: &[u8]) -> Result<(), Self::Error> {
        (**self).dcs_write(command, params).await
    }

    async fn dcs_read(&mut self, command: u8, out: &mut [u8]) -> Result<(), Self::Error> {
        (**self).dcs_read(command, out).await
    }

    async fn dcs_read_u8(&mut self, command: u8) -> Result<u8, Self::Error> {
        (**self).dcs_read_u8(command).await
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use crate::ErrorKind;
    use crate::mock::{DsiRecord, MockDsiCommandBus};
    use alloc::vec;

    #[test]
    fn selects_standard_dcs_write_data_types() {
        assert_eq!(dcs_write_data_type(0), DT_DCS_SHORT_WRITE_0);
        assert_eq!(dcs_write_data_type(1), DT_DCS_SHORT_WRITE_1);
        assert_eq!(dcs_write_data_type(2), DT_DCS_LONG_WRITE);
        assert_eq!(dcs_write_data_type(32), DT_DCS_LONG_WRITE);
    }

    #[test]
    fn mut_ref_and_mock_dsi_bus_record_writes_and_reads() {
        fn probe_via<B: DsiCommandBus>(mut bus: B) -> Result<([u8; 3], u8), B::Error> {
            bus.dcs_write(0xe0, &[0x00])?;
            bus.dcs_write(0x11, &[])?;
            let mut id = [0u8; 3];
            bus.dcs_read(0x04, &mut id)?;
            let pm = bus.dcs_read_u8(0x0a)?;
            Ok((id, pm))
        }

        let mut mock = MockDsiCommandBus::new()
            .with_read_response(0x04, &[0x93, 0x65, 0x04])
            .with_read_response(0x0a, &[0x9c]);
        let (id, pm) = probe_via(&mut mock).unwrap();
        assert_eq!(id, [0x93, 0x65, 0x04]);
        assert_eq!(pm, 0x9c);
        assert_eq!(
            mock.records(),
            vec![
                DsiRecord::Write(0xe0, vec![0x00]),
                DsiRecord::Write(0x11, vec![]),
                DsiRecord::Read(0x04, 3),
                DsiRecord::Read(0x0a, 1),
            ]
        );

        mock.fail_next(ErrorKind::Timeout);
        assert_eq!(
            DsiCommandBus::dcs_read_u8(&mut mock, 0x0a),
            Err(ErrorKind::Timeout)
        );
    }

    #[test]
    fn mock_dsi_short_response_zero_pads_tail() {
        let mut mock = MockDsiCommandBus::new().with_read_response(0x04, &[0x93]);
        let mut buf = [0xffu8; 3];
        DsiCommandBus::dcs_read(&mut mock, 0x04, &mut buf).unwrap();
        assert_eq!(buf, [0x93, 0x00, 0x00]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_dsi_mock_and_blocking_wrapper_work() {
        use crate::asynch::Blocking;
        use crate::mock::block_on;

        let mut mock = MockDsiCommandBus::new()
            .with_read_response(0x04, &[0x93, 0x65, 0x04])
            .with_pending_polls(1);
        let id = block_on(async {
            AsyncDsiCommandBus::dcs_write(&mut mock, 0x11, &[])
                .await
                .unwrap();
            let mut buf = [0u8; 3];
            AsyncDsiCommandBus::dcs_read(&mut mock, 0x04, &mut buf)
                .await
                .unwrap();
            buf
        });
        assert_eq!(id, [0x93, 0x65, 0x04]);

        let mut wrapped = Blocking::new(MockDsiCommandBus::new().with_read_response(0x0a, &[0x9c]));
        let pm = block_on(AsyncDsiCommandBus::dcs_read_u8(&mut wrapped, 0x0a)).unwrap();
        assert_eq!(pm, 0x9c);
    }
}
