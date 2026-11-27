use lemnos_driver_tca9548a::{ADDR_BASE, ADDR_MAX, DEFAULT_ADDRESS, Status, Tca9548a};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Default)]
struct TestPin {
    log: Vec<bool>,
}

impl PinErrorType for TestPin {
    type Error = ErrorKind;
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), ErrorKind> {
        self.log.push(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), ErrorKind> {
        self.log.push(true);
        Ok(())
    }
}

#[test]
fn validates_address_and_channel_bounds() {
    let bus = MockI2c::new().with_raw_target(DEFAULT_ADDRESS);
    assert_eq!(
        Tca9548a::new(bus.clone(), 0x6F).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tca9548a::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Tca9548a::new(bus.clone(), ADDR_BASE).is_ok());
    assert!(Tca9548a::new(bus.clone(), ADDR_MAX).is_ok());

    let mut mux = Tca9548a::with_default_address(bus.clone());
    assert_eq!(mux.select_channel(8), Err(Status::INVALID_ARGUMENT));
    assert!(bus.target(DEFAULT_ADDRESS).unwrap().raw_writes.is_empty());
}

#[test]
fn selects_channels_masks_reads_back_and_handles_faults() {
    let bus = MockI2c::new()
        .with_raw_target(DEFAULT_ADDRESS)
        .with_registers(DEFAULT_ADDRESS, 0, &[0x05]);
    let mut mux = Tca9548a::with_default_address(bus.clone());

    assert_eq!(mux.cached_mask(), None);
    mux.select_channel(0).unwrap();
    assert_eq!(mux.cached_mask(), Some(0x01));
    mux.select_channel(7).unwrap();
    assert_eq!(mux.cached_mask(), Some(0x80));
    mux.select_mask(0x05).unwrap();
    assert_eq!(mux.cached_mask(), Some(0x05));
    mux.disable_all().unwrap();
    assert_eq!(mux.cached_mask(), Some(0x00));
    assert_eq!(
        bus.target(DEFAULT_ADDRESS).unwrap().raw_writes,
        vec![vec![0x01], vec![0x80], vec![0x05], vec![0x00]]
    );

    assert_eq!(mux.read_mask().unwrap(), 0x05);
    assert_eq!(mux.cached_mask(), Some(0x05));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(mux.select_channel(1), Err(Status::BUSY));
    assert_eq!(mux.cached_mask(), None);

    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Tca9548a::<MockI2c>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 20_000);
}

#[test]
fn steady_state_channel_switching_allocates_nothing() {
    let bus = MockI2c::new()
        .with_raw_target(DEFAULT_ADDRESS)
        .with_registers(DEFAULT_ADDRESS, 0, &[0x01]);
    bus.set_logging(false);
    let mut mux = Tca9548a::with_default_address(bus);

    let (_, allocs) = allocations(|| {
        for ch in 0..8 {
            mux.select_channel(ch).unwrap();
        }
        let _ = mux.read_mask().unwrap();
        mux.disable_all().unwrap();
    });
    assert_eq!(allocs, 0);
}
