# Curve tuning

The tool has built-in default curves. `tune` fits them to your host.

## Strategy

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

## Search

The result of step 3 is the first result of the search, if its temperatures became level. The search then selects each new duty from the earlier results:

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

## New curves

A group gets a new curve only if it needs the airflow: its temperature is within 5 C of its target, or it is the nearest to its target. The other groups keep their curves.

A new curve has three points. For the DIMM group in the example:

| Point | Temperature | Duty |
|---|---|---|
| Start | a little above idle | 35% |
| Full load | 59.5 C, where the temperature became level | 60% |
| Limit | 70 C | 100% |

In this example, the CPU is much cooler than 75 C, so it keeps its curve. A new CPU curve has its limit at 80 C.

If the new curves fail the proof, `tune` adds 5% duty and tests again, at most 3 times.

## Time

`tune` forecasts the final temperature from the heating curve, so that it does not wait for each step to become level:

- A step can end when the temperatures are level, or when the forecast stays within 1 C for 1 minute.
- A forecast decides only if it is 1 C or more below the target, or more than 1 C above it.
- A search step ends early if it clearly cannot pass.
- Steps 3 and 5 use no forecast, because the duty changes with the temperature. They wait for level temperatures.
- A step that reaches 15 minutes without a result does not pass.

The BMC sometimes has no reading for a DIMM for some seconds. `tune` keeps the last good value. It stops if a sensor has no valid reading for 20 s.

## Limits of the method

- `tune` measures idle and full load only. The duties between these points are straight lines, not measurements.
- A heavier load than the test, or warmer room air, gives higher temperatures. The curves then ask for more duty, up to 100%.
- All fans get the same duty during the test.

## Run it

`tune` writes `tune-report.txt` and `tune-samples.csv` to `/var/lib/fanctld`. If a test fails or there are memory errors, it does not change the config. Start it with this command, which stops the service and starts it again afterwards:

```sh
systemd-run --unit=fanctld-tune -p Conflicts=fanctld.service -p After=fanctld.service \
  -p ExecStopPost="/usr/local/sbin/fanctld max" \
  -p ExecStopPost="/bin/systemctl --no-block start fanctld" \
  /usr/local/sbin/fanctld tune --mem 32
journalctl -fu fanctld-tune
```
