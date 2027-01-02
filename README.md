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

1. **Fan mapping.** Find which PWM channel drives which fan. The tool does this automatically.
2. **Curve tuning.** Find the lowest duty that holds the temperatures under a real load. Automatic tuning is under development. The curves in `fanctld.toml` are starting values.

## Default fan curves

These are the starting curves in `fanctld.toml`. They are not tuned for every host.

```mermaid
xychart-beta
    title "Default fan curves"
    x-axis "Temperature (C)" [40, 45, 50, 55, 60, 65, 70, 75, 80]
    y-axis "Fan duty (%)" 0 --> 100
    line "CPU" [40, 40, 40, 46.7, 53.3, 60, 70, 80, 100]
    line "DIMM" [40, 40, 50, 60, 70, 80, 100, 100, 100]
```

The exact curve points are:

- CPU: 50 C/40%, 65 C/60%, 75 C/80%, 80 C/100%.
- DIMM: 45 C/40%, 55 C/60%, 65 C/80%, 70 C/100%.

The CPU slope increases after 65 C and again after 75 C. The DIMM slope increases after 65 C.

Between points, the duty rises in a straight line. For example, a DIMM temperature of 50 C gives 50% duty. The hottest DIMM counts. By default, each fan gets the higher of the CPU and DIMM duties.

The minimum allowed duty is 35%, but these curves never request less than 40%.

### Observed during a 30-minute LLM workload

The chart below aligns all five temperature readings with the curve requests and the commanded duty at each of the 21 log entries from 22:00:45 to 22:33:48 on Jan 1. Entries are evenly spaced even when the time between them varies.

```mermaid
---
config:
  xyChart:
    width: 920
    height: 395
    xAxis:
      labelFontSize: 10
  themeVariables:
    xyChart:
      plotColorPalette: '#b7d7eb, #a13e29, #7358a3, #2166ac, #258266, #8c6413, #ad176a, #343e51'
---
xychart-beta
    title "Sensor temperatures and fan duty at each logged change"
    x-axis "Log entry time (22:mm:ss)" ["00:45", "01:10", "01:35", "02:10", "02:50", "03:35", "04:35", "05:50", "07:15", "09:10", "21:16", "22:26", "23:21", "26:36", "27:51", "29:34", "29:36", "30:30", "32:06", "32:10", "33:48"]
    y-axis "Temperature (°C) or duty (% PWM)" 30 --> 70
    bar "Logged PWM command" [42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64, 66, 60, 62, 58, 56, 50, 49, 44, 40]
    line "Tctl" [49.1, 50.1, 50.5, 49.2, 52.4, 51.1, 52.4, 54.2, 54.6, 54.2, 53.5, 54.1, 54.1, 40.1, 51.2, 39.6, 39.4, 36.9, 34.4, 34.2, 33.6]
    line "DIMM C0" [44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 55, 52, 53, 51, 51, 48, 45, 45, 43]
    line "DIMM D0" [46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 55, 56, 53, 53, 50, 47, 47, 44]
    line "DIMM G0" [45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 55, 54, 51, 52, 50, 50, 47, 45, 45, 43]
    line "DIMM H0" [44, 45, 46, 47, 49, 49, 51, 52, 53, 53, 54, 54, 53, 50, 51, 49, 49, 46, 44, 44, 42]
    line "Default CPU curve request" [40, 40.1, 40.7, 40, 43.2, 41.5, 43.2, 45.6, 46.1, 45.6, 44.7, 45.5, 45.5, 40, 41.6, 40, 40, 40, 40, 40, 40]
    line "Default DIMM curve request" [42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64, 66, 60, 62, 56, 56, 50, 44, 44, 40]
```

The temperature lines are red for `Tctl`, purple for C0, blue for D0, green for G0, and ochre for H0. The logged triggering temperature follows D0 through 22:32:10, then switches to `Tctl` (33.6 °C) at 22:33:48.

The magenta line shows the default CPU curve evaluated at `Tctl`. The dark gray line shows the default DIMM curve evaluated at the hottest DIMM reading. The DIMM request was at least as high as the CPU request at every logged event, so it also shows the combined target before hysteresis and ramp-down. The light blue bars show the PWM command recorded by the daemon. At 22:32:06, the curves requested 44% and the daemon logged 49%. By 22:32:10 it had reached 44%.

## How the fan duty is chosen

`fanctld` creates one duty request for each sensor group.

1. Read the sensors.
2. Use the hottest valid reading in each group. The DIMM group uses the hottest of its four DIMMs.
3. Apply the group's curve. Use linear interpolation between points.
4. Choose the highest request for each fan. The default fan configuration uses both groups.
5. Apply the minimum duty and the rise and fall rules.

Set `groups` in a `[[fan]]` entry to limit the groups for that fan. Omit it to use all groups.

For example, suppose the CPU is 48.4 C and the hottest DIMM is 46 C.

- The CPU is below 50 C, so the CPU request is 40%.
- The DIMM curve gives `40 + 20 × (46 - 45) / (55 - 45) = 42%`.
- The DIMM request is higher. The target for each fan is 42%.

A rise in duty happens immediately. With the default configuration, a fall happens by 1 percentage point each second. For example, a fall from 50% to 40% passes through 49%, 48%, and so on. The 3 C hysteresis can hold the current request during a small temperature drop.

The log's `trigger` field names the sensor in the deciding group. The `fans` field lists the fans that received the same duty change. Fan RPM can differ even when the duty percentage is the same.

## Fan channels

Fan mapping on the target board gave this result:

| PWM channel | Fan |
|---|---|
| 0 | `CPU_FAN` |
| 1 | no fan responded |
| 2 | `SYS_FAN_1` |
| 3 | `SYS_FAN_2` |
| 4 | `SYS_FAN_3` |
| 5 | `SYS_FAN_4` |
| 6, 7 | no fan responded |

## Fan mapping

Fan mapping finds which fans each PWM channel drives. It changes one channel at a time and measures the fan speeds. It does not measure or change the fan curves.

If the config has no `[[fan]]` entries and there is no saved result, the daemon maps the fans at first start. This takes approximately 160 s.

```mermaid
flowchart LR
    A["100% all channels<br/>Wait 10 s, read RPMs"] --> B["Each channel:<br/>40%, wait, read RPMs, restore 100%"]
    B --> C{"More channels?"}
    C -- Yes --> B
    C -- No --> D{"All fans mapped?"}
    D -- Yes --> E["Save fans.toml"]
    D -- No --> F["Save nothing"]
```

Each test waits 10 s. A fan is mapped when its speed drops by more than 150 RPM and 15%. The result is saved to `/var/lib/fanctld/fans.toml`.

Example from the target board, for channel 2:

| Fan | Speed at 100% | Speed at 40% | Result |
|---|---|---|---|
| `SYS_FAN_1` | 2208 RPM | 828 RPM | Channel 2 drives this fan |
| `CPU_FAN` | 2208 RPM | 2208 RPM | No response |

Safety during fan mapping:

- Only one channel at a time is at 40%.
- Fan mapping checks the CPU and DIMM temperatures each second. It stops after 3 bad checks in sequence. A check is bad if a temperature is 70 C or more, or cannot be read.
- If fan mapping stops early, it sets the channel under test back to 100% and saves nothing.

After fan mapping:

- The daemon drives all channels that the BMC accepts, also those where no fan responded.
- If fan mapping is not complete at first start, all channels follow the curves.

To map the fans again, stop the service and run `fanctld map`.

## How it operates

- It sends IPMI requests to `/dev/ipmi0`. It does not start `ipmitool`.
- It reads the CPU temperature from `k10temp` and the DIMM temperatures from the BMC.
- Each fan gets the highest duty that its sensor groups ask for.
- Fan speed increases immediately. It decreases by 1% each second, after the temperature falls by 3 C.
- The duty is never less than 35%.
- The daemon writes a duty when it changes, and again every 60 s.

## Safety

- A reading that is 0 C, missing or out of range is a failure.
- After 3 failures in sequence on the CPU sensor, all fans go to 100%.
- A DIMM sensor must fail for 25 s, because the BMC sometimes has no reading for some seconds.
- `stress` and `map` keep the last good value. They stop if a sensor has no reading for 20 s.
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

## Curve tuning

Automatic curve tuning is under development. To change a curve, edit `/etc/fanctld.toml` and restart the service.

## Install

Do these steps on the host, as `root`:

```sh
install -m 755 fanctld /usr/local/sbin/fanctld
install -m 644 fanctld.toml /etc/fanctld.toml
install -m 644 fanctld.service /etc/systemd/system/fanctld.service
systemctl daemon-reload
systemctl enable --now fanctld
```
