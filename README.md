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

The BIOS has no temperature-based fan curve. The fans stay at a fixed low speed, also under load. `fanctld` supplies the curve in software.

## Goal

Keep the host cool and quiet. There are two steps:

1. **[Fan mapping](doc/fan-mapping.md).** Find which PWM channel drives which fan. The daemon does this automatically at first start.
2. **[Curve tuning](doc/curve-tuning.md).** Find the lowest duty that holds the temperatures under a real load. The curves in `fanctld.toml` are starting values until you run `fanctld tune`.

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

Limits:

- If the full host stops responding, the daemon cannot change the fans. The BMC can then keep the last duty.
- The daemon does not read GPU temperatures. A hot GPU does not increase the fan speed.

## Log

The service writes to the system journal. Read it with `journalctl -u fanctld`. It writes one line when the fans speed up, When they slow down, it writes one line for each 10% step and one when they reach the new speed:

```
fan duty=43 prev=42 reason=rise trigger=P0_UMC2_CH_D0 trigger_c=42.0 Tctl=35.1 P0_UMC2_CH_D0=42.0 fans=CPU_FAN,SYS_FAN_1
```

| Key | Meaning |
|---|---|
| `duty`, `prev` | The new duty, and the duty in the line before, in % |
| `reason` | `start`, `rise`, `fall` or `failsafe` |
| `trigger`, `trigger_c` | The sensor that decides the duty, and its temperature |
| Sensor names | The last good temperature of each sensor, in C |
| `fans` | The fans that changed |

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
fanctld map                  # find the fans on each PWM channel and save them
fanctld stress               # load the host for tests
fanctld tune --mem 32        # measure the curves under load, propose new ones
fanctld max                  # set all fans to 100%
```

Each command accepts `--config PATH`. The default is `/etc/fanctld.toml`.

`map` changes the fan speeds and does not ask for confirmation. Each tested channel stays at 100% after the test.

## Load test

`stress` makes heat without other tools. It stops at a CPU temperature of 80 C or a DIMM temperature of 70 C.

```sh
fanctld stress --secs 600                          # all CPU threads
fanctld stress --cpu 40 --mem 32                   # CPU and 32 GiB of memory
fanctld stress --cpu 0 --disk /dev/nvme0n1         # disk reads only
```

- Memory load also checks the data and reports errors. It is not a full memory test.
- Disk load never writes, because writes wear out an SSD. It opens a drive or an existing file read-only.
- An SSD can return empty areas without a flash read, so those areas make less heat.
- The command leaves at least 4 GiB of memory free.

## Install

Do these steps on the host, as `root`:

```sh
install -m 755 fanctld /usr/local/sbin/fanctld
install -m 644 fanctld.toml /etc/fanctld.toml
install -m 644 fanctld.service /etc/systemd/system/fanctld.service
systemctl daemon-reload
systemctl enable --now fanctld
```
