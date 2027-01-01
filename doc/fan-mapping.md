# Fan mapping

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

## Lowest fan speed

`fanctld map --min` also finds how low each fan can go. For each channel with a fan, it tries 35, 30, 25, 20, 15 and 10% duty. It stops when a fan is below 300 RPM, then sets the channel back to 100%.

- It only reports the result. It does not change `min_duty`, and the tool does not accept a duty below 35%.
- A fan that turns at a low duty can fail to start from a stop at that duty. Keep a margin.
- A stalled fan can add a "Lower Critical" event to the BMC event log.

## Fan channels on the target board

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
