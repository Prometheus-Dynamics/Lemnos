# Building the shipped programs

The programs an OS image ships are listed once, in `packaging/shipped.txt`: `lemnosd`, `lemnos-ctl`
and `lemnos-orion`. The files an image installs from `packaging/` (the units, rules, scripts and drop-ins) are
listed in `packaging/files.txt`, which is the one place a packager reads for them; see
[packaging/README.md](../packaging/README.md). `scripts/check-shipped.sh` reads `shipped.txt`, and this page lists each program in its
table. The image builder builds them `--locked --offline` from vendored sources, with the
`service` profile, for each target below. The kernel module is built separately:
[kernel-module.md](kernel-module.md), "For an image builder", and the symbols a board kernel needs, in
[kernel-config.md](kernel-config.md). The slot board's kernel requirements are the machine-read file
[contracts/slot-kernel.toml](../contracts/slot-kernel.toml), which an image builder reads from the tree
(the table in kernel-config.md is checked against it).

## The lock file

`Cargo.lock` is tracked. A change to any `Cargo.toml` changes it in the same commit. The gate's
first step, `cargo metadata --locked`, fails when the lock does not match the manifests, and says
what to run:

```text
cargo metadata --format-version 1 >/dev/null
```

Then commit the `Cargo.lock` that run changed. It keeps every version already locked and adds only
what the manifests newly need. Other cargo calls in the gate leave a consistent lock unchanged.

## The builder's paths

Build the shipped programs with `scripts/service-build.sh` (it runs `cargo build --locked --profile
service` with the arguments given). It maps the cargo home to `/cargo` and the checkout to `/lemnos`
in every path rustc writes into a binary (the panic locations of registry, git and vendored crates),
so the bytes are the same whoever builds them, in whatever home and directory. A plain `cargo build`
writes the builder's home directory into four of the seven programs. The script refuses when
`RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` is set, since either would replace the maps and the target
link flags below. `scripts/check-shipped-paths.sh [--target <triple>]` builds the seven programs in
two cargo homes, compares them byte for byte and looks for both homes' paths and the checkout's; CI
runs it.

## Vendored, offline build

```text
cargo vendor --locked vendor/ > vendor-config.toml
# append vendor-config.toml to .cargo/config.toml (keep the repository's target settings)
scripts/service-build.sh --offline --target <triple> -p <package>
```

`cargo vendor` also vendors the Orion git dependency of `service/orion`, pinned by `rev` in its
manifest.

## Targets

`.cargo/config.toml` holds one entry per musl target. Each links with `rust-lld` and Rust's
self-contained musl, with `+crt-static`, so no C cross toolchain or container is needed. The page
size (`-zmax-page-size`) is the alignment of the loadable segments, and it must not be larger than
the smallest page size the target's kernels use:

- `aarch64-unknown-linux-musl`: `0x10000` (64 KiB). arm64 kernels run with 4, 16 or 64 KiB pages,
  so the binary is aligned for 64 KiB to run on all of them.
- `armv7-unknown-linux-musleabihf`: `0x1000` (4 KiB). 32-bit ARM Linux has only 4 KiB pages.
- `riscv64gc-unknown-linux-musl`: `0x1000` (4 KiB). Mainline RISC-V Linux has only 4 KiB pages.

The builder adds to these settings; it does not replace them.

## Profile

The `service` profile (`Cargo.toml`) is the shipped profile: `opt-level = "z"`, fat LTO, one codegen
unit, `panic = "unwind"` (required: it is what lets the host contain a panicking driver), and
`strip = true`. The smallest reasonable footprint, not a fixed budget. On the same base, one codegen
unit was 1 to 2 percent smaller than the default 16 on aarch64 (lemnosd 2004048 to 1979760 bytes,
lemnos-ctl 699048 to 692992, lemnos-orion 789552 to 775912).

## Shipped programs

| Binary (`-p` package)           | Binary name       | Features needed                                               | Musl targets built (`--locked --offline`, `service`, rust-lld) |
|---------------------------------|-------------------|---------------------------------------------------------------|-----------------------------------------------------------------|
| `lemnosd` (`lemnosd`)           | `lemnosd`         | none (`fake-devices` is for the simulated board only)         | `aarch64-unknown-linux-musl`, `armv7-unknown-linux-musleabihf`, `riscv64gc-unknown-linux-musl` |
| `lemnos-ctl` (`lemnos-ctl`)     | `lemnos-ctl`      | none                                                          | the same three                                                  |
| `lemnos-orion` (`lemnos-orion`) | `lemnos-orion`    | none (Orion is pinned by its git `rev`)                       | the same three                                                  |
| `lemnos-slot-init` (`service/slot-init`) | `lemnos-slot-init` | none | the same three (the initramfs's `/init`, static)                |
| `lemnos-good-boot` (`service/good-boot`) | `lemnos-good-boot` | none (the good-boot deadline's waiter, plain `std`) | the same three |
| `lemnos-restart` (`service/restart-helper`) | `lemnos-restart` | none (the root restart helper, plain `std`; packaging/README.md, "The restart helper") | the same three |
| `lemnos-way-back` (`service/way-back`) | `lemnos-way-back` | none (the firmware's way back from an initramfs, plain `std`; docs/slots.md, "The way back with no daemon") | the same three |

Stripped sizes, from the vendored builds of this table (bytes):

| Binary          | aarch64 musl | armv7 musleabihf | riscv64 musl |
|-----------------|-------------:|-----------------:|-------------:|
| `lemnosd`       | 2018968      | 2021444          | 2017376      |
| `lemnos-ctl`    | 732632       | 714820           | 728928       |
| `lemnos-orion`  | 775368       | 768908           | 772048       |
| `lemnos-slot-init` | 491768   | 466144           | 483896       |
| `lemnos-good-boot` | 391800   | 368780           | 386056       |
| `lemnos-way-back` | 345984   | 323672           | 343648       |

`lemnos-way-back` was measured from a worktree build of its change the same way (`cargo build --locked --profile service --target <triple> -p lemnos-way-back`); stripped and statically linked, `file` reports the right machine for each triple.

`lemnos-good-boot` was measured from a worktree build of this change (`cargo build --locked --profile service --target <triple> -p lemnos-good-boot`), not the vendored tree; it is stripped and statically linked, and `file` reports the right word size and machine for each triple.

`lemnos-slot-init` was measured from a worktree build (`cargo build -p lemnos-slot-init --profile
service --target <triple>`, the repo's rust-lld config) on the I5c branch, which added the UBI
path, not from the vendored tree. It is plain `std` with no serde and no async.

The worktree build of the same commit gave `lemnos-ctl` 733224 and `lemnos-orion` 775912 on
aarch64: the same to within 0.1 percent. The sizes move with the base; these are measured on this
base only.

Verified: each of the nine (program, target) pairs built with `cargo build --locked --offline
--profile service --target <triple> -p <package>` from a `cargo vendor` tree, with a `PATH` where
`cc`, `gcc`, `g++`, `clang` and `ld` fail when run. The host build scripts were compiled first with
the host toolchain, because rustc needs the host linker for them; the target links did not use any C
tool. Each result is `stripped` and of the right word size (`file`).

Not run: the glibc targets; the vendored build of `lemnos-slot-init`; a board.

## The source revision

`lemnosd`, `lemnos-ctl` and `lemnos-slot-init` embed the Lemnos source commit they were built from.
`lemnosd --version` and `lemnos-ctl --version` print `<program> <version> (<commit>)`, with the full
40-digit commit. Each start of `lemnosd` writes that same line first on the error output, and
`lemnos-slot-init` writes it as its first log line.

The commit is chosen in this order, by `engine/source-rev`:

1. `LEMNOS_SOURCE_REV`, set by the image builder to the locked commit. It must be exactly 40 lowercase
   hex digits. Any other value, including an empty one, fails the build.
2. Otherwise `git rev-parse HEAD` in the package directory. No network. Works in a git worktree.
3. Otherwise the literal `unknown`, so a build with no git and no variable still succeeds.

An image builder sets both `LEMNOS_SOURCE_REV=<locked commit>` and `LEMNOS_REQUIRE_SOURCE_REV=1`. With the
second one set to `1`, a build that finds neither a valid `LEMNOS_SOURCE_REV` nor a git commit fails
instead of falling back to `unknown`. Only `1` counts as set.

The build does not add a dirty marker: the commit alone is what a reproducible build depends on. Rebuilds
run when the variable changes or when HEAD moves, not on every build.

## One build, the same programs

`lemnosd`, `lemnos-ctl`, `lemnos-orion` and `lemnos-slot-init` must not depend on which of them are built
together. Cargo unifies a crate's features across one build, so a feature one program asks for would
reach the others in a merged build and not when they are built alone. Each shipped program therefore
depends on `service/shipped-features`, a crate with no code: its manifest lists every feature the
shipped programs ask of the crates they share, and a program that needs one the others do not still
lists it there. A test-only feature (`fake`, `alloc-count`) is for dev-dependencies, and does not
belong in that list.

`scripts/check-products.sh`, run by the gate, builds the four together and alone on the `service`
profile. Each compiled unit must resolve to the same features in both, and each binary must be
byte-identical to its solo build (`cmp`). A shared crate or feature added to a shipped program goes in
`service/shipped-features/Cargo.toml`.

The workspace tests build each crate with every feature any member asks of it, test features included,
so they never build the set a crate ships with when that set is smaller. `scripts/check-features.sh`,
run by the gate, finds each workspace crate whose shipped set differs from its tested set and runs its
library tests in exactly the shipped set (failing if a dev-dependency would pull a feature back in),
then lints and builds every crate's `--no-default-features` and `--all-features` forms. A test that
reaches the same code of the crate in both sets is not run again: the crate's tests are built in both
sets with their LLVM IR, compared function by function, and only the tests that reach a difference run
(`scripts/feature-tests.py`). Each crate's result is kept under the target directory
(`check-features` in it), keyed on everything that decides it (`scripts/features-cache.py`): the
toolchain, the build configuration, the feature sets and every file of the workspace packages the
crate can depend on. A crate whose key is unchanged reuses its pass and runs only its selected tests
again; a changed one is checked again. The gate runs the step in a lane of its own, beside the tail
lane, with a target directory of its own (`lane-features` under the target directory), so it never
waits on another lane's build lock. `LIST=1` prints the sets without running them.

## No C in the shipped programs

`scripts/check-shipped.sh` (run by the gate) takes each program's normal and build dependency tree.
It fails if the tree holds a crate that compiles C or runs a C generator (`cc`, `cmake`, `bindgen`,
`pkg-config`, `vcpkg`, `cxx-build` and similar), or a `-sys` crate from outside the workspace that
is not on its allow list. The one allowed foreign `-sys` crate is `linux-raw-sys`: generated Rust
bindings to the Linux uapi, with no build script. It also fails if `docs/building.md` does not list a
shipped program. `engine/capi/build.rs` runs a C compiler, but it is the C library, not a shipped
program.

## Building `lemnos-ctl` as a host tool

`lemnos-ctl tree` runs on a build host and writes an image's device-tree overlay, boot files and udev
or mdev permission fragments from a board file. What follows was run on this PC at the I5i6 head
(`testing/board-runs/I5i6.md`, "The one invocation"); each claim names its run.

**One invocation with every output.** The reference board (`testing/boards/reference.toml`, `record =
"tryboot"`, `soc = "bcm2712-rp1"`), run at the I5i8 head:

```text
lemnos-ctl tree --socs <repo>/socs testing/boards/reference.toml -o overlay.dts \
  --modprobe modprobe.conf --cmdline cmdline.txt --udev udev.rules --mdev mdev.conf \
  --manifest-boot manifest-boot.json --cmdline-slot cmdline-slot.txt --slot a1
```

Exit 0; nothing refused. Files written: `overlay.dts` 2964 bytes, `modprobe.conf` 949, `cmdline.txt` 86,
`udev.rules` 1124, `mdev.conf` 1326, `manifest-boot.json` 110 and `cmdline-slot.txt` 92. `--uboot-config FILE`
writes the U-Boot Kconfig fragment the board's U-Boot is built with for a `record = "uboot"` board
([Boards](boards.md#u-boot-environment-system-slots-record--uboot)).

**The boot partition is one image.** `tree --boot-dir` is removed and the flag is refused (the message names
`boot-partition`). `lemnos-ctl boot-partition` writes everything it wrote, in the image, and the payload bays
besides (see [Slots](slots.md#the-boot-partition-payload-bays)):

```text
lemnos-ctl boot-partition --layout-of testing/boards/reference.toml --socs <repo>/socs --min-size
lemnos-ctl boot-partition --layout-of BOARD --socs <repo>/socs --slot a1 --payload DIR --firmware FW --size BYTES --out boot.img
lemnos-ctl boot-partition --layout-of BOARD --socs <repo>/socs --verify boot.img
```

`--firmware FW` is the directory holding the files the board declares beyond the five roles: each
`firmware_overlays` entry as `<name>.dtbo` and each `firmware_files` entry (on the Raspberry Pi 5
`overlay_map.dtb` and `hat_map.dtb`, which `scripts/firmware-maps.sh` builds from the pinned kernel tree).
A board that declares any refuses a build without it, naming them. Repeatable `--extra-file SRC:DEST`
places caller-supplied files outside Lemnos's owned files and `slots/` bays (for example,
`pieeprom.upd` and `pieeprom.sig` at the volume root), sorted deterministically with fixed FAT
timestamps (`1980-01-01`). Any destination that collides with an owned root file, pointer, record,
`slots/`, another extra file or a FAT 8.3 short name is refused by name; `--min-size` and `--verify`
accept the same flag. On a `record = "tryboot"` board the
image is checked with the firmware-layout rules before it is written, as `lemnos-ctl firmware-check`
would check it with the board's `device_tree_names` and `firmware_filters`; when a rule fails the
check's lines are printed and nothing is written (`the image fails N firmware-layout rule(s) (listed
above): FILE was not written`). The image `--out` writes is the whole partition, a standalone FAT image
(option R of the boot-partition plan); `--add-to` is the other way, below.

`lemnos-ctl firmware-check IMAGE --dtb NAME [--trial | --dir PREFIX] [--filter NAME]...` reads any boot
partition image as the Pi firmware does and prints one `ok`/`BAD` line per rule, then
`firmware-layout rule N: PASS` or `FAIL (n BAD)` ([Slots](slots.md#firmware-layout-what-the-firmware-loads-checked)).

`boot-partition --add-to DUMP` adds the same files, without `default.txt` and `config.txt`, to a dump of a
FAT16 boot partition another system boots from, and writes the changed sector ranges and an undo file
([Slots](slots.md#adding-to-an-existing-boot-partition)).

The reference board's `--min-size` is 39523840 bytes (its made-up bays: 11 MiB kernel, 1 MiB initramfs). With
`--payload DIR` (five files named for the roles: `kernel`, `initramfs`, `device-tree`, `cmdline`,
`board-overlay`, and nothing else: a file of any other name is refused by name, `<dir>: the payload directory holds "x", which this board's boot partition does not store (it stores: kernel, initramfs, device-tree, cmdline, board-overlay): nothing was written`, in `--min-size` and in the image build alike, the same rule the install applies to a slot bundle's `boot.files`) it prints the same minimum first, then `role stored_bytes bay_bytes` per role. A `record = "tryboot"` image holds
`config.txt`, `tryboot.txt`, `default.txt`, `previous.txt`, `trial.txt` (two sectors each), `trial.rec`,
`reason.rec`, `episodes.rec`, `slot-layout.toml`, `firmware-overlays.txt` and the three bay sets; a
`record = "uboot"` image holds `slot-layout.toml`, `firmware-overlays.txt`, `uboot-env.txt`, `boot.cmd` (with the board's `lemnos_usb` and `lemnos_led` lines before
the script), `reason.rec` and the bay sets. The U-Boot environment partition is the disk image's, not this
image's.

**Output formats** (the three modes a build script reads):

- `--min-size` prints ONE line: the smallest `--size` in bytes, decimal digits and a newline, nothing
  else (`39523840`). Read it with `read n` or `int(line)`.
- `--min-size --payload DIR` prints that same line FIRST, then five lines `role stored_bytes bay_bytes`
  (three fields separated by one space; roles in the order `kernel`, `initramfs`, `device-tree`,
  `cmdline`, `board-overlay`; `stored_bytes` is the payload file's size, `bay_bytes` the board's bay).
  When a payload is larger than its bay the lines are printed and the exit is non-zero, with the error
  `the payload of <roles> is bigger than its bay: rebuild with a larger bay or a smaller payload`.
- `--out FILE` prints one line, `wrote FILE: N bytes, slot ID, minimum M bytes`.
- `--verify FILE` prints one line per finding, `ok  <what was checked>` or `BAD <what failed>` (the status
  word padded to three characters, then a space), reads the image or a dump of a partition and writes
  nothing. The exit is 0 when every line is `ok`; otherwise it is non-zero and the error is
  `FILE: N finding(s) failed`.
- `--verify FILE --layout-of BOARD --dtmerge TOOL` also applies each declared firmware overlay on this host to
  each committed bay's `board.dtb`, with `TOOL` (the dtmerge command line: `TOOL BASE MERGED OVERLAY name=value ...`,
  the parameters from the board's `dtoverlay=` line), one overlay after another, then checks the board's
  `expect_nodes` in the merged tree. Each line says `applies on host, not loaded by firmware`. Lemnos does not
  build or ship `TOOL`: it is passed in by path. A board with no overlays is verified exactly as without the flag.

**A slot bundle** is written and verified by the same tool, after `tree` and `boot-partition` (the
sequence: `tree` writes the overlay, `--manifest-boot` and `--cmdline-slot`; `bundle` makes the slot's bundle and
the boot files with the root hash filled in; `boot-partition` takes those files as the first slot's payload):

```text
lemnos-ctl tree --socs <repo>/socs BOARD -o overlay.dts --cmdline-slot cmdline-slot.txt --slot a1
# payload/ holds kernel, initramfs, device-tree, cmdline (cmdline-slot.txt), board-overlay
lemnos-ctl bundle --layout-of BOARD --socs <repo>/socs --slot a1 --payload payload --firmware FW --rootfs rootfs.erofs \
  --verity-table verity.txt --product P --version V --key-file signing.seed --payload-out payload-final --out a1.bundle
lemnos-ctl bundle --layout-of BOARD --socs <repo>/socs --verify a1.bundle --pubkey signing.pub
lemnos-ctl boot-partition --layout-of BOARD --socs <repo>/socs --slot a1 --payload payload-final --firmware FW --size BYTES --out boot.img
```

Output of the first `bundle`: `slot ID: product P, version V, board B`, `root hash HEX`, `signed with key id HEX`
(or `unsigned`), `payload written to DIR` and `wrote FILE: N bytes, SHA-256 HEX`. Output of `--verify`: one line
per check, `ok `, `BAD` or `n/a ` then `check: text`, then `ok` or `refused: N` (exit 0 or 1). The format and
every refusal are in [Slots](slots.md#writing-one-with-lemnos-ctl).

A board file that cannot be built is refused naming the file, the device and the key, for example
`BOARD.toml: system-slots device "slots": uboot_env_size is needed for the "uboot" record (an integer)`.

`--bridge-env FILE` writes a fragment containing only the board-derived bridge settings (to assemble after
`packaging/systemd/lemnos-orion.env.example` into `/etc/lemnos/lemnos-orion.env`): its USB link line,
`LEMNOS_ORION_LINKS=<gadget device id>=<link name>` (a comment only for a board with no gadget;
[Boards](boards.md#serving-the-link-at-boot)), and for the devices that take files the
`LEMNOS_ORION_FILES=<device>=<dir>` line (a slot device's `<data>/slots/.incoming`, a flash device's
`/run/lemnos-flash`) and the `LEMNOS_ORION_STREAMS=<device>=<name>+<name>` line (a flash device's
`image.img.xz+image.img`). `--bridge-dropin FILE` writes the bridge unit's drop-in from the same list:
`ReadWritePaths=-<dir> ...`. A device whose driver takes files and has no place here is refused by name.
Neither was part of the run above: their golden test is `service/ctl/tests/bridge_env.rs`.

**The SoC map.** A board with `soc = NAME` reads `DIR/NAME.toml`, where `DIR` is `--socs DIR`, or the relative
directory `socs` in the working directory when `--socs` is absent (`load_map` in `service/ctl/src/lib.rs`).
Nothing is compiled in. `--map FILE` names one map file instead. For the reference board the map is
`socs/bcm2712-rp1.toml`; the run above used `--socs <repo>/socs`.

**The board overlay.** `-o` writes DTS source (not a blob); compile it with `dtc -@` (see
[boards.md](boards.md#the-board-overlay-file)). The run compiled it with `dtc -@ -I dts -O dtb` (exit 0).

**What building needs.** Checked with a fresh `CARGO_HOME` for each case:

- `cargo build -p lemnos-ctl --locked` online: exit 0. Cargo fetched the crates.io crates in `Cargo.lock` **and**
  the git checkout of `https://github.com/Prometheus-Dynamics/Orion.git` at rev `4d51aa23`. `lemnos-ctl`'s own
  code does not use Orion, but its manifest enables the shipped baseline's `orion` feature
  (`service/ctl/Cargo.toml:20`, which turns on `dep:orion` at `service/shipped-features/Cargo.toml:43`), so
  `cargo tree -p lemnos-ctl` lists the git package. The manifests were read on 2026-11-29; the three checks
  below were recorded earlier and were not run again for this note.
  `service/orion` declares those git dependencies, and the workspace member is part of the resolution.
- The same build offline with only the crates.io cache (no Orion checkout): fails with `can't checkout from
  'https://github.com/Prometheus-Dynamics/Orion.git': you are in the offline mode`. So the git source must be
  present, from the network or from a vendor directory.
- `cargo vendor --locked DIR` (run online) vendors the Orion sources too (`DIR/orion`, and the other Orion crates).
  Then `cargo build -p lemnos-ctl --locked --offline --config <the vendor config>` from an **empty** `CARGO_HOME`:
  exit 0. The vendor config is the output of `cargo vendor` (its `[source.*]` entries).
- At run time `lemnos-ctl tree` reads nothing but its arguments: the board file, the SoC map, and the outputs.
  The layout contract is embedded (`include_str!("../../../contracts/slot-layout.toml")` in `boot_dir.rs`), so
  the built binary needs no file from the repository.
