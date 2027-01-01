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
2. **Curve tuning.** Find the lowest duty that holds the temperatures under a real load. This step is not done yet. The curves in `fanctld.toml` are starting values.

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
flowchart TD
    start(["Start"]) --> all["Set all channels 0 to 7 to 100%.<br/>Skip each channel that the BMC rejects."]
    all --> high["Wait 10 s. Read all fan speeds."]
    high --> low["Set one channel to 40%.<br/>Wait 10 s. Read all fan speeds."]
    low --> restore["Set the channel back to 100%."]
    restore --> match["Record each fan that slowed by more than<br/>150 RPM and more than 15%."]
    match --> more{"More channels?"}
    more -- Yes --> high
    more -- No --> complete{"Did each fan respond<br/>to a channel?"}
    complete -- Yes --> save["Save the result to<br/>/var/lib/fanctld/fans.toml"]
    complete -- No --> nosave["Save nothing."]
```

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
- After 3 failures in sequence on one sensor, all fans go to 100%.
- The daemon sets all fans to 100% when it stops or panics.
- The systemd unit has a watchdog. It also runs `fanctld max` after a crash or `SIGKILL`.

Limits:

- If the full host stops responding, the daemon cannot change the fans. The BMC can then keep the last duty.
- The daemon does not read GPU temperatures. A hot GPU does not increase the fan speed.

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

## Curve tuning

The tool has built-in default curves. `tune` fits them to your host.

### Strategy

Keep the load fully on and decrease the fan duty. Find the lowest duty at which the temperatures still become level below the targets.

| Target | Limit |
|---|---|
| CPU | 75 C |
| DIMM | 60 C |

The load is CPU arithmetic and, with `--mem`, memory traffic. Without `--disk`, it does not use a disk. It does not use a GPU.

| Step | Load | Fans | Purpose |
|---|---|---|---|
| 1. Cool down | off | 100% | Start from a cold state |
| 2. Idle | off | 35% | Measure the idle temperatures |
| 3. Current curves | on | follow the curves | Get the "before" result |
| 4. Search | on | one fixed duty at a time | Find the lowest duty that holds the targets |
| 5. Proof | on | follow the new curves | Make sure that the new curves hold the targets |
| 6. Cool down and apply | off | 100% | Write the new curves to the config |

### Search

The result of step 3 is the first result of the search. The search then selects each new duty from the earlier results:

1. With results on one side only, it tries the middle of the range that remains.
2. With one pass and one failure, it estimates the duty that gives the target.
3. It stops when it knows the lowest duty to within 5%.

Example with illustrative numbers:

| Duty | DIMM temperature | Result |
|---|---|---|
| 66% (current curves) | 58 C | pass |
| 50% | 63 C | fail |
| 60% | 59.5 C | pass |
| 55% | 61 C | fail |

The answer is 60%.

### New curves

Each group gets a curve with three points. For the DIMM group in the example:

| Point | Temperature | Duty |
|---|---|---|
| Start | a little above idle | 35% |
| Full load | 59.5 C, where the temperature became level | 60% |
| Limit | 70 C | 100% |

The CPU curve uses the CPU temperatures, and its limit is 80 C.

If the new curves fail the proof, `tune` adds 5% duty and tests again, at most 3 times.

### Time

`tune` forecasts the final temperature from the heating curve, so that it does not wait for each step to become level:

- A step can end when the temperatures are level, or when the forecast stays within 1 C for 1 minute.
- A forecast decides only if it is 1 C or more below the target, or more than 1 C above it.
- A search step ends early if it clearly cannot pass.
- The proof uses no forecast. It waits for level temperatures.
- A step that reaches 15 minutes without a result does not pass.

### Limits of the method

- `tune` measures idle and full load only. The duties between these points are straight lines, not measurements.
- A heavier load than the test, or warmer room air, gives higher temperatures. The curves then ask for more duty, up to 100%.
- All fans get the same duty during the test.

### Run it

`tune` writes `tune-report.txt` and `tune-samples.csv` to `/var/lib/fanctld`. If a test fails or there are memory errors, it does not change the config. Start it with this command, which stops the service and starts it again afterwards:

```sh
systemd-run --unit=fanctld-tune -p Conflicts=fanctld.service -p After=fanctld.service \
  -p ExecStopPost="/usr/local/sbin/fanctld max" \
  -p ExecStopPost="/bin/systemctl --no-block start fanctld" \
  /usr/local/sbin/fanctld tune --mem 32
journalctl -fu fanctld-tune
```

## Install

Do these steps on the host, as `root`:

```sh
install -m 755 fanctld /usr/local/sbin/fanctld
install -m 644 fanctld.toml /etc/fanctld.toml
install -m 644 fanctld.service /etc/systemd/system/fanctld.service
systemctl daemon-reload
systemctl enable --now fanctld
```
