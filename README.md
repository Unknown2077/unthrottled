# unthrottled

[![Crates.io](https://img.shields.io/crates/v/unthrottled)](https://crates.io/crates/unthrottled)
[![License: MIT](https://img.shields.io/github/license/Unknown2077/unthrottled)](LICENSE)

`unthrottled` is a Linux daemon written in Rust that overrides aggressive
firmware power and temperature limits on Intel CPUs. It periodically restores
package power limits (PL1/PL2) and the temperature target in MSR and MCHBAR
registers when the embedded controller or BIOS resets them.

> [!CAUTION]
> `unthrottled` runs as root and writes directly to CPU MSRs and chipset MMIO
> registers. Bad power, temperature, voltage, or current values can make a
> system unstable or damage hardware. Check your CPU limits and cooling before
> enabling the service.

## Features

- Independent `[AC]` and `[BATTERY]` profiles for PL1, PL2, time windows, and
  temperature trip targets.
- Instant AC/battery profile switching via UPower and automatic reapplication
  after suspend/hibernation via `systemd-logind` over D-Bus.
- Undervolting (`CORE`, `GPU`, `CACHE`, `UNCORE`, `ANALOGIO`) and `IccMax`
  overrides where firmware permits.
- Optional `cTDP`, `HWP_Mode`, and `Disable_BDPROCHOT` controls.
- Direct sysfs PCI config discovery (with `setpci` fallback), `pread`/`pwrite`
  MSR I/O, and volatile 64-bit MCHBAR MMIO writes.
- Automatic config reload on file changes (retaining the previous valid config
  if an edit has syntax errors).
- Real-time throttling cause, VCore, and RAPL power monitoring (`--monitor`).
- Sandboxed systemd service unit (`CapabilityBoundingSet`, `DevicePolicy=closed`,
  `ProtectSystem=strict`, `PrivateNetwork=yes`).

## Installation

### From crates.io

```sh
cargo install unthrottled
```

### From source

Requires Rust 1.88+ (edition 2024):

```sh
git clone https://github.com/Unknown2077/unthrottled.git
cd unthrottled
cargo test
cargo build --release
```

### Systemd service

```sh
sudo install -Dm755 target/release/unthrottled /usr/local/bin/unthrottled
sudo install -Dm644 systemd/unthrottled.service /etc/systemd/system/unthrottled.service
sudo systemctl daemon-reload
sudo systemctl enable --now unthrottled.service
```

## Configuration

The default configuration path is `/etc/throttled.conf` (override with `--config`),
compatible with existing `throttled.conf` files:

```ini
[GENERAL]
Enabled: True
Sysfs_Power_Path: /sys/class/power_supply/AC*/online
Autoreload: True

[AC]
Update_Rate_s: 5
PL1_Tdp_W: 25
PL1_Duration_s: 28
PL2_Tdp_W: 35
PL2_Duration_S: 0.002
Trip_Temp_C: 85

[BATTERY]
Update_Rate_s: 30
PL1_Tdp_W: 15
PL1_Duration_s: 28
PL2_Tdp_W: 25
PL2_Duration_S: 0.002
Trip_Temp_C: 80
```

These are example values only; adjust them for your CPU and cooling capacity.
When `Autoreload: True` is enabled, valid edits take effect automatically on
the next tick without restarting the service.

### Undervolting and IccMax

Voltage offsets can be configured per profile in `[UNDERVOLT.AC]` and
`[UNDERVOLT.BATTERY]` (zero or negative millivolts down to `-1000` mV). On
Skylake and newer CPUs, keep `CORE` and `CACHE` equal.

Many 10th-gen and newer Intel laptops lock the voltage mailbox in BIOS or
microcode (Plundervolt mitigation); on those systems, voltage writes are
ignored by hardware and read back `0 mV` in `--debug` mode.

`[ICCMAX.AC]` and `[ICCMAX.BATTERY]` accept absolute current limits in amperes
(`CORE`, `GPU`, `CACHE`), not offsets. Check stock values with `--monitor`
before modifying them.

## Operation and diagnostics

Check service status and logs:

```sh
systemctl status unthrottled.service
journalctl -u unthrottled.service -b
```

Run live monitoring or register readback checks in the foreground (stop the
service first so two instances do not write registers concurrently):

```sh
sudo systemctl stop unthrottled.service
sudo unthrottled --monitor
sudo unthrottled --monitor 0.5
sudo unthrottled --debug
```

Press `Ctrl+C` to stop, then restart the service. Run `unthrottled --help` for
all flags (`--config`, `--debug`, `--monitor`, `--force`, `--log`, `--version`).

## Requirements and known conflicts

- Linux on a supported **Intel** CPU (for AMD Ryzen laptops, use
  [`RyzenAdj`](https://github.com/FlyGoat/RyzenAdj)).
- Kernel built with `CONFIG_X86_MSR` (built-in or module) and `CONFIG_DEVMEM=y`
  for MCHBAR MMIO writes.
- System D-Bus with UPower and `systemd-logind`.
- Root privileges.

**Secure Boot / Kernel Lockdown:** Kernel Lockdown blocks direct MSR and
`/dev/mem` writes. Kernels with `CONFIG_IO_STRICT_DEVMEM` can also block
`/dev/mem` while allowing MSR writes; `unthrottled` warns and continues in
MSR-only mode.

**`thermald`:** Can compete over RAPL and thermal limits. Test with and without
`thermald` (or `thermald --adaptive`) on your hardware before disabling it.

**TLP:** Only overlaps if `HWP_Mode: True` is enabled under `[AC]`. By default
`HWP_Mode` is unset and `IA32_HWP_REQUEST` is left untouched.

## Removal

```sh
sudo systemctl disable --now unthrottled.service
sudo rm -f /etc/systemd/system/unthrottled.service /usr/local/bin/unthrottled
sudo systemctl daemon-reload
```

## License

MIT — see [LICENSE](LICENSE). Originally inspired by
[`throttled`](https://github.com/erpalma/throttled).
