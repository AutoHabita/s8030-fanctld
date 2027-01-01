# s8030-fanctld

`fanctld` is a fan control daemon for the Tyan S8030GM2NE board with an AMD EPYC CPU, on Proxmox VE.

## The problem

The fans stay at a fixed low speed when the host is under load. The BMC does not increase them enough to cool the DIMMs.

At idle, the sensors showed these speeds:

| Fan | Speed |
|---|---|
| `CPU_FAN` | 1380 RPM |
| `SYS_FAN_1` to `SYS_FAN_4` | 552 RPM |

The BMC event log also has two DIMM events with the status "Upper Critical going high". The limit is 85 C.

| Time (BMC clock, 2026-12-31) | DIMM | Reading at the event | Reading 2 s later |
|---|---|---|---|
| 20:29:23 | `P0_UMC3_CH_C0` | 114 C | 55 C |
| 21:04:32 | `P0_UMC2_CH_D0` | 114 C | 61 C |

The 114 C readings are probably sensor errors, not real temperatures:

- A DIMM cannot cool by more than 50 C in 2 s.
- The two DIMMs show the same value.

The cause of these readings is not known. The readings 2 s later (55 C and 61 C) are much higher than the idle temperature of approximately 40 C. Thus better cooling under load is still necessary.

`fanctld` treats a DIMM reading above 105 C as a failed read. One such reading does not change the fan speed. 3 in sequence set all fans to 100%.

## Status

- The unit tests pass.
- The `sensors` and `run --dry-run` commands operate correctly on the target host.
- No one has run `calibrate` yet. Only PWM channel 0 is probably correct (`CPU_FAN`). Channels 1 to 4 in `fanctld.toml` are guesses.
- The daemon has not controlled real fans yet, and the service is not installed.

Run `calibrate` and correct `fanctld.toml` before you install the service.

## How it operates

- It sends IPMI requests to `/dev/ipmi0`. It does not start `ipmitool`.
- It reads the CPU temperature from `k10temp` and the DIMM temperatures from the BMC.
- Each fan gets the highest duty that its sensor groups ask for.
- Fan speed increases immediately. It decreases by 1% each second, after the temperature falls by 3 C.
- The duty is never less than 35%.
- The daemon writes a duty when it changes, and again every 60 s.

## Safety

- A reading that is 0 C, missing or out of range is a failure.
- After 3 failures in sequence on one sensor, all fans go to 100%.
- The daemon sets all fans to 100% when it stops or panics.
- The systemd unit has a watchdog. It also runs `fanctld max` after a crash or `SIGKILL`.

Limit: if the full host stops responding, the daemon cannot change the fans. The BMC can then keep the last duty.

## Build

```sh
rustup target add x86_64-unknown-linux-musl
cargo test
cargo build --release --target x86_64-unknown-linux-musl
```

The result is one static binary.

## Commands

```sh
fanctld sensors              # read the sensors and fans, change nothing
fanctld run --dry-run        # show the duties, write nothing
fanctld calibrate            # find the fans on each PWM channel
fanctld max                  # set all fans to 100%
```

Each command accepts `--config PATH`. The default is `/etc/fanctld.toml`.

`calibrate` changes the fan speeds. Each tested channel stays at 100% after the test.

## Install

Do these steps on the host, as `root`:

```sh
install -m 755 fanctld /usr/local/sbin/fanctld
install -m 644 fanctld.toml /etc/fanctld.toml
install -m 644 fanctld.service /etc/systemd/system/fanctld.service
systemctl daemon-reload
systemctl enable --now fanctld
```
