//! Steady state of the INA2xx rail-health watch allocates nothing: ticking across
//! nominal, degraded, and recovering samples produces zero heap allocations.

use lemnos_core::{Config, ConfigValue, Driver, Health, Resources};
use lemnos_driver_ina2xx::{Ina2xx, chip};
use lemnos_measure::test_alloc::{Counting, allocations};
use lemnos_sim::{Layout, SimBoard, SimI2c};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SECOND: u64 = 1_000_000_000;

fn set16(sim: &SimI2c, register: u8, value: u16) {
    sim.set_word(chip::DEFAULT_ADDRESS, register, &value.to_be_bytes());
}

#[test]
fn rail_health_watch_steady_state_allocates_nothing() {
    let mut board = SimBoard::new();
    let sim = board.add_i2c("bus");
    sim.attach(chip::DEFAULT_ADDRESS, Layout::Words);
    set16(&sim, 0xfe, chip::MANUFACTURER_TI);
    set16(&sim, 0xff, 0x2260);
    set16(&sim, 0x02, 4000); // 5.000 V
    set16(&sim, 0x04, 0);

    let entries = [
        ("chip", ConfigValue::Str("ina226")),
        ("shunt_ohms", ConfigValue::Float(0.01)),
        ("max_current_a", ConfigValue::Float(8.192)),
        ("bus_warn_below_v", ConfigValue::Float(4.6)),
        ("current_warn_above_a", ConfigValue::Float(1.0)),
    ];
    let mut resources = Resources::new(&mut board, None);
    let mut driver = Ina2xx::bind(&mut resources, &Config::new(&entries)).unwrap();
    // Initial verification tick before measuring steady state.
    Driver::tick(&mut driver, 0);
    assert_eq!(Driver::health(&driver), Health::Ok);

    // Nominal tick allocates nothing.
    let (_, allocs) = allocations(|| {
        let _ = Driver::tick(&mut driver, SECOND);
        assert_eq!(Driver::health(&driver), Health::Ok);
        assert_eq!(Driver::figures(&driver).iter().count(), 0);
    });
    assert_eq!(allocs, 0, "nominal ina2xx watch tick allocated");

    // Under-voltage dip (4.340 V < 4.600 V): test fixture update outside measurement.
    set16(&sim, 0x02, 3472);
    let (_, allocs) = allocations(|| {
        let _ = Driver::tick(&mut driver, 2 * SECOND);
        assert!(matches!(Driver::health(&driver), Health::Degraded(_)));
        assert_eq!(Driver::figures(&driver).iter().count(), 2);
    });
    assert_eq!(allocs, 0, "degraded ina2xx watch tick allocated");

    // Recovery back to 5.000 V across the 3 s clear window.
    set16(&sim, 0x02, 4000);
    let (_, allocs) = allocations(|| {
        for step in 3..=6 {
            let _ = Driver::tick(&mut driver, step * SECOND);
            let _ = Driver::health(&driver);
            let _ = Driver::figures(&driver);
        }
        assert_eq!(Driver::health(&driver), Health::Ok);
    });
    assert_eq!(allocs, 0, "recovery ina2xx watch ticks allocated");
}
