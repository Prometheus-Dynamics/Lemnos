# Contract base hashes

Every wire contract's tag and **base hash**, as this revision builds them. A typed client compares
its base hash with the device's when it opens a contract, and refuses the open when they differ.
Added methods and fields are outside the base: a client binds a device whose driver has more or
fewer of them, and a method the other side lacks is refused at its call, by name.
[Writing a driver](writing-a-driver.md#additive-and-breaking-changes) gives the rule, and
[wire](wire.md) the core and part hashes the socket compares.

A build that puts more than one Lemnos revision in one image can compare these lines between the
revisions without building: a client's line and the daemon's line for one tag must be equal.

`testing/crates/contract-hashes` keeps this page true. Its tests fail when a line is not this
build's, and when a contract crate is missing from its list. When a contract's base moves, print
the lines and replace those below:

```sh
cargo run -q -p lemnos-contract-hashes
```

`accelerometer/1 base hash: 0xfa7617318969b33f`

`camera.frames/1 base hash: 0x84f3fa025a0951e7`

`camera.isp/1 base hash: 0x5a7921cba5b34a20`

`camera.receiver/1 base hash: 0x95aaa7c9d0ce1d60`

`camera.sensor/1 base hash: 0x4d6f4b4bddf78636`

`codec.block/1 base hash: 0xd2f2f17fc8dbe36a`

`display/1 base hash: 0x22160383a1612cc7`

`fan-control/1 base hash: 0xdc53417ac6ad2dff`

`fan/1 base hash: 0x5dab136ed5227ce1`

`gpu-lease/1 base hash: 0xa91d6e77e9cd9ccd`

`gyroscope/1 base hash: 0x6af97be3acc54eb3`

`image.blend/1 base hash: 0x7cf5511c981abeaa`

`image.convert/1 base hash: 0x9dc144130a06746f`

`image.scaler/1 base hash: 0x35e2e7c622ee88d4`

`indicator/1 base hash: 0x78978222dd970f79`

`isp.isp600/1 base hash: 0x5ac20894f91acb06`

`isp.pisp/1 base hash: 0x613d73681c661b8b`

`lemnos.files/1 base hash: 0x2481101dc43449a6`

`lens/1 base hash: 0xfec59427684e7db9`

`light/1 base hash: 0x9afc706b53f2c641`

`magnetometer/1 base hash: 0x73b25422f7a40397`

`npu/1 base hash: 0x9db6798c8169083f`

`orientation/1 base hash: 0x46613173c6345352`

`pixels/1 base hash: 0xb320c90394119c89`

`power-monitor/1 base hash: 0x0790b8ea27f1ec99`

`power-switch/1 base hash: 0x690283d9620e96aa`

`raw-bus/1 base hash: 0xee5acf1cc8c01e10`

`self-test/1 base hash: 0x6aff59ade5c0bef1`

`sim.camera/1 base hash: 0x8478fc4ef340ccc6`

`system.flash/1 base hash: 0xcab60ed5d1098774`

`system.identity/1 base hash: 0xbdb6627ca69d645f`

`system.netdev/1 base hash: 0x42b553af3bf028c5`

`system.operator/1 base hash: 0xfd8679ac3f911d4e`

`system.reboot/1 base hash: 0xface08cdca5b68c0`

`system.security-precondition/1 base hash: 0x436bdf18d866e921`

`system.security/1 base hash: 0xe060a86af2d91c75`

`system.slots/1 base hash: 0xab19a1e7d0b755c6`

`system.start/1 base hash: 0x99e21d864a4f444b`

`system.stats/1 base hash: 0x6e93b511f8a6b439`

`system.storage/1 base hash: 0x9ccc8f9d78d768b1`

`system.throttled/1 base hash: 0x997345d4e9dfce6b`

`system.usb/1 base hash: 0x37d9749d039eea2a`

`temperature/1 base hash: 0xc77f0ded2da1235c`

`usb.function/1 base hash: 0x16930250d8e9aeaf`

`voltage/1 base hash: 0x3366c342f80e13f4`
