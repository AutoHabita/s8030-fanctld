# s8030-fanctld

`fanctld` is a fan control daemon for the Tyan S8030GM2NE board with an AMD EPYC CPU, on Linux.

## Requirements

- A Tyan S8030GM2NE board. The command that sets the fan duty is specific to Tyan. Other Tyan boards may accept it, but no one has tested them.
- Linux with `/dev/ipmi0` and the `k10temp` driver (AMD CPUs).
- `root` access.
- systemd, if you use the supplied service unit.
- DIMMs in slots C0, D0, G0 and H0. For other slots, change `sensors` in `fanctld.toml`.

The only tested system is Proxmox VE 9.3.1. Other Linux distributions with these items should work.

## The problem

The motherboard has no hardware fan curve. The fans stay at a fixed low speed, also under load. `fanctld` supplies the curve in software.

## Status

The service is installed and enabled on the target host. These items operated correctly there:

- The automatic calibration at first start.
- Fan control at idle, at 40% duty.
- A service stop and a `SIGKILL`. Each one set the fans to 100%.

No one has tested these items on the host:

- Fan speed increases under load.
- A watchdog timeout.
- A host restart.

## Fan channels

Calibration on the target board gave this result:

| PWM channel | Fan |
|---|---|
| 0 | `CPU_FAN` |
| 1 | no fan responded |
| 2 | `SYS_FAN_1` |
| 3 | `SYS_FAN_2` |
| 4 | `SYS_FAN_3` |
| 5 | `SYS_FAN_4` |
| 6, 7 | no fan responded |

## Calibration

If the config has no `[[fan]]` entries and there is no saved result, the daemon calibrates at first start. This takes approximately 160 s.

- The daemon saves the result to `/var/lib/fanctld/fans.toml`.
- It drives all channels that the BMC accepts, also those where no fan responded.
- Calibration stops if a CPU or DIMM temperature is 70 C or more, or cannot be read, 3 times in sequence.
- If calibration is not complete, all channels follow the curves and nothing is saved.

To calibrate again, stop the service and run `fanctld calibrate`.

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
fanctld calibrate            # find the fans on each PWM channel and save them
fanctld max                  # set all fans to 100%
```

Each command accepts `--config PATH`. The default is `/etc/fanctld.toml`.

`calibrate` changes the fan speeds and does not ask for confirmation. Each tested channel stays at 100% after the test.

## Install

Do these steps on the host, as `root`:

```sh
install -m 755 fanctld /usr/local/sbin/fanctld
install -m 644 fanctld.toml /etc/fanctld.toml
install -m 644 fanctld.service /etc/systemd/system/fanctld.service
systemctl daemon-reload
systemctl enable --now fanctld
```
