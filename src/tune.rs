//! Measure idle, measure the current curves under load, search for the lowest
//! duty that holds the targets, then prove the new curves under the same load.

use crate::config::{self, Config, Source};
use crate::control::{curve, Fan, Group, FULL};
use crate::ipmi::{self, Device, SensorInfo};
use crate::{daemon, mapping, stress, sys, Args};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// The search stops when it knows the lowest passing duty to this step.
const GRID: u8 = 5;
/// Length of the trend that decides if a temperature still moves.
const SPAN_SECS: u64 = 180;
const MIN_STEP_SECS: u64 = 240;
const MAX_STEP_SECS: u64 = 900;
/// Settled: no temperature moves faster than this (0.2 C per minute).
const SETTLED_SLOPE: f64 = 0.2 / 60.0;
/// A pass must still hold if the present trend goes on for this long.
const LOOK_AHEAD_SECS: f64 = 300.0;
const TICK: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub struct Limits {
    /// The proposed curves must hold the temperature at or below this.
    pub target: f64,
    /// A step stops above this. The proposed curve asks for 100% here.
    pub stop: f64,
}

fn limits(source: Source) -> Limits {
    match source {
        Source::K10temp => Limits { target: 75.0, stop: 80.0 },
        Source::Ipmi => Limits { target: 60.0, stop: 70.0 },
    }
}

/// Recent temperatures. A line through them shows the trend, which works also
/// with sensors that only report whole degrees.
#[derive(Default)]
struct Window(VecDeque<(u64, Vec<f64>)>);

impl Window {
    fn push(&mut self, secs: u64, temps: Vec<f64>) {
        self.0.push_back((secs, temps));
        while self.0.front().is_some_and(|f| secs - f.0 > SPAN_SECS) {
            self.0.pop_front();
        }
    }

    fn full(&self) -> bool {
        matches!((self.0.front(), self.0.back()), (Some(a), Some(b)) if b.0 - a.0 >= SPAN_SECS - 10)
    }

    fn groups(&self) -> usize {
        self.0.back().map_or(0, |s| s.1.len())
    }

    /// Degrees per second, by least squares.
    fn slopes(&self) -> Vec<f64> {
        let n = self.0.len() as f64;
        let mean_t = self.0.iter().map(|s| s.0 as f64).sum::<f64>() / n;
        let spread: f64 = self.0.iter().map(|s| (s.0 as f64 - mean_t).powi(2)).sum();
        (0..self.groups())
            .map(|i| {
                let sum: f64 = self.0.iter().map(|s| (s.0 as f64 - mean_t) * s.1[i]).sum();
                if spread > 0.0 { sum / spread } else { 0.0 }
            })
            .collect()
    }

    /// Mean of the last minute. It removes short CPU spikes.
    fn mean(&self) -> Vec<f64> {
        let Some(last) = self.0.back() else { return Vec::new() };
        let recent: Vec<_> = self.0.iter().filter(|s| last.0 - s.0 <= 60).collect();
        (0..last.1.len())
            .map(|i| recent.iter().map(|s| s.1[i]).sum::<f64>() / recent.len() as f64)
            .collect()
    }

    /// Decide if a step can end. `early` also ends a step that cannot pass.
    fn judge(&self, secs: u64, limits: &[Limits], early: bool) -> Option<End> {
        let (mean, slopes) = (self.mean(), self.slopes());
        let too_warm = mean
            .iter()
            .zip(&slopes)
            .zip(limits)
            .any(|((t, k), l)| *t > l.target && *k >= 0.0);
        if early && secs >= MIN_STEP_SECS / 2 && too_warm {
            Some(End::TooWarm)
        } else if secs >= MIN_STEP_SECS && self.full() && slopes.iter().all(|k| k.abs() <= SETTLED_SLOPE) {
            Some(End::Settled)
        } else if secs >= MAX_STEP_SECS {
            Some(End::Unsettled)
        } else {
            None
        }
    }
}

/// Only a settled step can pass, and only with room for the trend that is left.
fn passes(end: End, temps: &[f64], slopes: &[f64], limits: &[Limits]) -> bool {
    end == End::Settled
        && temps
            .iter()
            .zip(slopes)
            .zip(limits)
            .all(|((t, k), l)| t + k.max(0.0) * LOOK_AHEAD_SECS <= l.target)
}

/// Binary search for the lowest passing duty. `None` ends the search.
fn next_duty(failed: Option<u8>, passed: Option<u8>, floor: u8, guess: u8) -> Option<u8> {
    let middle = |a: u8, b: u8| {
        let m = ((a as u16 + b as u16) / 2) as u8;
        (m - m % GRID).clamp(a + 1, b - 1)
    };
    match (failed, passed) {
        (None, None) => Some(guess.clamp(floor, FULL)),
        (None, Some(p)) if p <= floor => None,
        (None, Some(p)) if p - floor <= GRID => Some(floor),
        (None, Some(p)) => Some(middle(floor, p)),
        (Some(f), None) if f >= FULL => None,
        (Some(f), None) if FULL - f <= GRID => Some(FULL),
        (Some(f), None) => Some(middle(f, FULL)),
        (Some(f), Some(p)) if p.saturating_sub(f) <= GRID => None,
        (Some(f), Some(p)) => Some(middle(f, p)),
    }
}

/// A curve that asks for `duty` at the temperature that `duty` gave under load.
/// So the control loop comes to rest there.
pub fn propose(idle: f64, hold: f64, duty: u8, floor: u8, limit: Limits) -> Vec<(f64, u8)> {
    let hold = hold.ceil().min(limit.stop - 1.0);
    let start = (idle.ceil() + 3.0).min(hold - 1.0);
    let mut points = vec![(start, floor), (hold, duty.max(floor))];
    points.push((limit.stop, FULL));
    points
}

#[derive(Clone)]
struct Measure {
    duty: u8,
    temps: Vec<f64>,
    slopes: Vec<f64>,
    inlet: Option<f64>,
    rpm: Vec<f64>,
    watts: Option<f64>,
    secs: u64,
    end: End,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Settled,
    /// Above a target and not falling.
    TooWarm,
    Unsettled,
    TooHot,
}

enum Mode<'a> {
    Fixed(u8),
    Curves(&'a [Vec<(f64, u8)>]),
}

struct Rig {
    dev: Device,
    groups: Vec<daemon::Live>,
    limits: Vec<Limits>,
    max_valid: Vec<f64>,
    channels: Vec<u8>,
    fans: Vec<SensorInfo>,
    floor: u8,
    hysteresis: f64,
    ramp: f64,
    inlet: Option<SensorInfo>,
    /// Every sample, so that a run can be examined later.
    log: std::fs::File,
    step: u32,
}

fn cpu_energy_uj() -> Option<u64> {
    std::fs::read_to_string("/sys/class/powercap/intel-rapl:0/energy_uj").ok()?.trim().parse().ok()
}

impl Rig {
    /// The hottest valid reading of each group. `None` if a sensor has no valid reading.
    fn temps(&mut self) -> Option<Vec<f64>> {
        let mut out = Vec::new();
        for (g, max) in self.groups.iter().zip(&self.max_valid) {
            out.push(daemon::hottest(g, &mut self.dev, *max)?);
        }
        Some(out)
    }

    fn set_all(&mut self, duty: u8) -> Result<(), String> {
        for &c in &self.channels {
            ipmi::set_duty(&mut self.dev, c, duty).map_err(|e| format!("channel {c}: {e}"))?;
        }
        Ok(())
    }

    /// After a hot step, run at 100% until there is room to measure again.
    fn cool_down(&mut self) -> Result<(), String> {
        for _ in 0..(MAX_STEP_SECS / TICK.as_secs()) {
            let cool = self
                .temps()
                .is_some_and(|t| t.iter().zip(&self.limits).all(|(t, l)| *t < l.stop - 3.0));
            if cool {
                return Ok(());
            }
            self.set_all(FULL)?;
            std::thread::sleep(TICK);
            if sys::stopping() {
                return Err("stopped by a signal".into());
            }
        }
        Err("the host does not cool down at 100%".into())
    }

    /// Hold one mode until `Window::judge` or a safety limit ends the step.
    fn step(&mut self, mode: Mode, early: bool) -> Result<Measure, String> {
        self.cool_down()?;
        self.step += 1;
        let mut control: Vec<Group> = match &mode {
            Mode::Fixed(_) => Vec::new(),
            Mode::Curves(c) => c
                .iter()
                .map(|p| Group::new(p.clone(), 1, (1.0, 125.0), 3, self.hysteresis))
                .collect(),
        };
        let mut fan = Fan::new(self.floor);
        let mut window = Window::default();
        let (mut bad, mut written, mut printed) = (0, None, 0);
        let start = Instant::now();
        let energy = cpu_energy_uj();
        loop {
            std::thread::sleep(TICK);
            if sys::stopping() {
                return Err("stopped by a signal".into());
            }
            let now = start.elapsed();
            let temps = self.temps();
            let safe = temps
                .as_ref()
                .is_some_and(|t| t.iter().zip(&self.limits).all(|(t, l)| *t < l.stop));
            bad = if safe { 0 } else { bad + 1 };
            let duty = match (&mode, &temps) {
                (Mode::Fixed(d), _) => *d,
                (Mode::Curves(_), Some(t)) => {
                    let demand = control
                        .iter_mut()
                        .zip(t)
                        .map(|(g, t)| {
                            g.record(0, Some(*t));
                            g.demand()
                        })
                        .fold(0.0, f64::max);
                    fan.step(demand, now, self.ramp)
                }
                // No reading: full speed until there is one.
                (Mode::Curves(_), None) => FULL,
            };
            if written != Some(duty) {
                self.set_all(duty)?;
                written = Some(duty);
            }
            if let Some(t) = temps {
                let list: Vec<String> = t.iter().map(|t| format!("{t:.1}")).collect();
                writeln_io(&mut self.log, &format!("{},{},{duty},{}", self.step, now.as_secs(), list.join(",")))?;
                window.push(now.as_secs(), t);
            }
            let end = if bad >= 3 {
                Some(End::TooHot)
            } else {
                window.judge(now.as_secs(), &self.limits, early)
            };
            let Some(end) = end else {
                if now.as_secs() / 60 > printed {
                    printed = now.as_secs() / 60;
                    let trend: Vec<String> =
                        window.slopes().iter().map(|k| format!("{:+.1}", k * 60.0)).collect();
                    println!(
                        "    {printed:>2} min  duty {duty}%  {}  (C/min {})",
                        self.show(&window.mean()),
                        trend.join(" ")
                    );
                }
                continue;
            };
            if end == End::TooHot {
                self.set_all(FULL)?;
            }
            let secs = now.as_secs().max(1);
            let watts = energy
                .zip(cpu_energy_uj())
                .and_then(|(a, b)| b.checked_sub(a))
                .map(|uj| uj as f64 / 1e6 / secs as f64);
            let rpm = self
                .fans
                .iter()
                .map(|f| f.read(&mut self.dev).ok().flatten().unwrap_or(f64::NAN))
                .collect();
            let inlet = self.inlet.as_ref().and_then(|s| s.read(&mut self.dev).ok().flatten());
            let m = Measure {
                duty,
                temps: window.mean(),
                slopes: window.slopes(),
                inlet,
                rpm,
                watts,
                secs,
                end,
            };
            println!("    result: duty {duty}%  {}  ({end:?} after {secs} s)", self.show(&m.temps));
            return Ok(m);
        }
    }

    fn show(&self, temps: &[f64]) -> String {
        let parts = self.groups.iter().zip(temps).map(|(g, t)| format!("{} {t:.0} C", g.name));
        parts.collect::<Vec<_>>().join("  ")
    }

    fn holds_targets(&self, m: &Measure) -> bool {
        passes(m.end, &m.temps, &m.slopes, &self.limits)
    }
}

fn report(rig: &Rig, idle: &[f64], before: &Measure, after: &Measure, old: &[Vec<(f64, u8)>], new: &[Vec<(f64, u8)>]) -> String {
    let mut r = String::new();
    let _ = writeln!(r, "\nRESULT (under load)\n{:<18}{:>12}{:>12}", "", "before", "after");
    let mut row = |name: &str, a: String, b: String| {
        let _ = writeln!(r, "{name:<18}{a:>12}{b:>12}");
    };
    row("fan duty", format!("{}%", before.duty), format!("{}%", after.duty));
    for (i, g) in rig.groups.iter().enumerate() {
        row(&format!("{} C", g.name), format!("{:.0}", before.temps[i]), format!("{:.0}", after.temps[i]));
    }
    for (i, f) in rig.fans.iter().enumerate() {
        row(&format!("{} RPM", f.name), format!("{:.0}", before.rpm[i]), format!("{:.0}", after.rpm[i]));
    }
    let watts = |m: &Measure| m.watts.map_or("-".into(), |w| format!("{w:.0}"));
    row("CPU watts", watts(before), watts(after));
    row("time to settle", format!("{} s", before.secs), format!("{} s", after.secs));
    let inlet = |m: &Measure| m.inlet.map_or("-".into(), |t| format!("{t:.0}"));
    row("inlet air C", inlet(before), inlet(after));
    row("ended by", format!("{:?}", before.end), format!("{:?}", after.end));
    let idle_duty = |c: &[Vec<(f64, u8)>]| {
        let d = c.iter().zip(idle).map(|(p, t)| curve(p, *t)).fold(0.0, f64::max);
        format!("{:.0}%", d.max(rig.floor as f64))
    };
    row("duty at idle", idle_duty(old), idle_duty(new));
    let _ = writeln!(r, "\nCurves [C, duty %]:");
    for (i, g) in rig.groups.iter().enumerate() {
        let list = |c: &[(f64, u8)]| c.iter().map(|p| format!("[{}, {}]", p.0, p.1)).collect::<Vec<_>>().join(", ");
        let _ = writeln!(r, "  {} before: [{}]", g.name, list(&old[i]));
        let _ = writeln!(r, "  {} after:  [{}]", g.name, list(&new[i]));
    }
    r
}

pub fn run(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    println!("Tuning runs a load and changes fan speeds. It takes 30 to 100 minutes.");
    if a.dry_run {
        println!("dry-run: nothing was changed.");
        return Ok(());
    }
    let _lock = sys::lock().map_err(|e| e.to_string())?;
    sys::catch_signals();
    let channels = daemon::safe_channels(&cfg);
    let (device, ch) = (cfg.device.clone(), channels.clone());
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        let _ = daemon::force_full(&device, &ch);
    }));

    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let groups = daemon::setup(&cfg, &mut dev)?;
    let fans = mapping::fan_sensors(&mut dev)?;
    let inlet = ipmi::scan_sensors(&mut dev)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|s| s.name == "MB_Air_Inlet");
    let state = std::path::Path::new(&cfg.state_file);
    if let Some(dir) = state.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let samples = state.with_file_name("tune-samples.csv");
    let mut log = std::fs::File::create(&samples).map_err(|e| format!("{}: {e}", samples.display()))?;
    let names: Vec<&str> = cfg.groups.iter().map(|g| g.name.as_str()).collect();
    writeln_io(&mut log, &format!("step,seconds,duty,{}", names.join(",")))?;
    let mut rig = Rig {
        dev,
        groups,
        limits: cfg.groups.iter().map(|g| limits(g.source)).collect(),
        max_valid: cfg.groups.iter().map(|g| g.max_valid_c).collect(),
        channels,
        fans,
        floor: cfg.min_duty,
        hysteresis: cfg.hysteresis_c,
        ramp: cfg.ramp_down_pct_per_sec,
        inlet,
        log,
        step: 0,
    };
    let old: Vec<_> = cfg.groups.iter().map(|g| g.curve.clone()).collect();

    // Leave threads free for the memory load.
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let load = stress::Load {
        cpu: a.load.cpu.or(Some(cores.saturating_sub(8).max(1))),
        mem_gib: a.load.mem_gib,
        disk: a.load.disk.clone(),
        secs: 0,
    };

    // Before the load adds heat: first remove old heat, then measure idle.
    let result = idle_baseline(&mut rig).and_then(|idle| {
        if !rig.holds_targets(&idle) {
            return Err(format!("idle does not hold the targets at {}%; is the host busy?", rig.floor));
        }
        stress::with_load(&load, || tune(&mut rig, &idle, &old))
    });
    let (tuned, memory_errors) = result.inspect_err(|_| {
        let _ = daemon::force_full(&cfg.device, &rig.channels);
    })?;
    let (text, new) = tuned.inspect_err(|_| {
        let _ = daemon::force_full(&cfg.device, &rig.channels);
    })?;
    println!("{text}");
    let path = state.with_file_name("tune-report.txt");
    std::fs::write(&path, &text).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("Saved to {} and {}.", path.display(), samples.display());

    // The load is off now. Remove its heat before the new curves take over.
    println!("cool down at 100% (no load, until the temperatures are level)");
    let cooled = rig.step(Mode::Fixed(FULL), false);
    let full = daemon::force_full(&cfg.device, &rig.channels);
    cooled?;
    full?;
    if memory_errors > 0 {
        return Err(format!("{memory_errors} memory errors during the load; curves not applied"));
    }
    let curves: Vec<_> = cfg.groups.iter().map(|g| g.name.clone()).zip(new).collect();
    config::apply_curves(&a.config, &curves)?;
    println!(
        "New curves are in {} (old file: {}.bak). The service uses them from its next start.",
        a.config, a.config
    );
    Ok(())
}

fn idle_baseline(rig: &mut Rig) -> Result<Measure, String> {
    println!("[1/5] cool down at 100% (no load, until the temperatures are level)");
    let cold = rig.step(Mode::Fixed(FULL), false)?;
    if cold.end != End::Settled {
        return Err("the temperatures did not settle at 100%; is the host busy?".into());
    }
    println!("[2/5] idle at {}% (no load, until the temperatures are level)", rig.floor);
    rig.step(Mode::Fixed(rig.floor), false)
}

fn writeln_io(file: &mut std::fs::File, line: &str) -> Result<(), String> {
    use std::io::Write;
    file.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())
}

/// The report, and the curves that passed the test.
type Tuned = (String, Vec<Vec<(f64, u8)>>);

fn tune(rig: &mut Rig, idle: &Measure, old: &[Vec<(f64, u8)>]) -> Result<Tuned, String> {
    println!("[3/5] current curves under load");
    let before = rig.step(Mode::Curves(old), false)?;

    println!("[4/5] search for the lowest duty that holds the targets");
    let guess = before.duty.div_ceil(GRID) * GRID;
    let (mut failed, mut best) = (None, None::<Measure>);
    while let Some(duty) = next_duty(failed, best.as_ref().map(|m| m.duty), rig.floor, guess) {
        let m = rig.step(Mode::Fixed(duty), true)?;
        if rig.holds_targets(&m) {
            best = Some(m);
        } else {
            failed = Some(duty);
        }
    }
    let best = best.ok_or("even 100% does not hold the targets; no curve is proposed")?;

    println!("[5/5] prove the new curves");
    // If the curves fail the test, ask for more duty at the same temperature.
    let mut duty = best.duty;
    for attempt in 1..=3 {
        let new: Vec<_> = (0..idle.temps.len())
            .map(|i| propose(idle.temps[i], best.temps[i], duty, rig.floor, rig.limits[i]))
            .collect();
        let after = rig.step(Mode::Curves(&new), false)?;
        if rig.holds_targets(&after) {
            let mut text = report(rig, &idle.temps, &before, &after, old, &new);
            let drift = before.inlet.zip(after.inlet).map_or(0.0, |(a, b)| (a - b).abs());
            if drift > 2.0 {
                text += "\nWARNING: the inlet air changed by more than 2 C. Compare with care.\n";
            }
            let power = before.watts.zip(after.watts).map_or(0.0, |(a, b)| (a - b).abs() / a);
            if power > 0.15 {
                text += "\nWARNING: the CPU load changed by more than 15%. Compare with care.\n";
            }
            return Ok((text, new));
        }
        println!("the curves at {duty}% did not hold the targets (attempt {attempt} of 3)");
        duty = (duty + GRID).min(FULL);
    }
    Err("no proposed curves held the targets; keep the current config".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    const DIMM: Limits = Limits { target: 60.0, stop: 70.0 };

    #[test]
    fn proposed_curve_passes_through_the_resting_point() {
        let c = propose(37.0, 51.4, 55, 35, DIMM);
        assert_eq!(c, [(40.0, 35), (52.0, 55), (70.0, 100)]);
    }

    #[test]
    fn proposed_curve_stays_valid_when_load_adds_little_heat() {
        let c = propose(37.0, 38.0, 35, 35, DIMM);
        assert!(c.windows(2).all(|w| w[1].0 > w[0].0 && w[1].1 >= w[0].1), "{c:?}");
    }

    /// Feed one group a temperature for each second.
    fn window(secs: u64, temp: impl Fn(u64) -> f64) -> Window {
        let mut w = Window::default();
        (0..=secs).step_by(2).for_each(|t| w.push(t, vec![temp(t)]));
        w
    }

    #[test]
    fn a_slow_climb_is_not_settled_and_cannot_pass() {
        // 0.5 C per minute in whole degrees, as a DIMM sensor reports it.
        let w = window(MAX_STEP_SECS, |t| (45.0 + t as f64 / 120.0).floor());
        assert_eq!(w.judge(MIN_STEP_SECS, &[DIMM], false), None);
        assert_eq!(w.judge(MAX_STEP_SECS, &[DIMM], false), Some(End::Unsettled));
        assert!(!passes(End::Unsettled, &[52.0], &[0.0], &[DIMM]));
    }

    #[test]
    fn level_temperature_settles_after_the_minimum_time() {
        let w = window(MIN_STEP_SECS, |t| if t % 40 == 0 { 55.0 } else { 54.0 });
        assert_eq!(w.judge(MIN_STEP_SECS - 2, &[DIMM], false), None);
        assert_eq!(w.judge(MIN_STEP_SECS, &[DIMM], false), Some(End::Settled));
    }

    #[test]
    fn a_step_that_cannot_pass_ends_early_only_if_not_falling() {
        let rising = window(150, |t| 61.0 + t as f64 / 100.0);
        assert_eq!(rising.judge(150, &[DIMM], true), Some(End::TooWarm));
        let falling = window(150, |t| 66.0 - t as f64 / 100.0);
        assert_eq!(falling.judge(150, &[DIMM], true), None);
    }

    #[test]
    fn a_pass_needs_room_for_the_remaining_trend() {
        assert!(passes(End::Settled, &[58.0], &[0.0], &[DIMM]));
        assert!(!passes(End::Settled, &[59.5], &[SETTLED_SLOPE], &[DIMM]));
    }

    #[test]
    fn search_finds_the_lowest_passing_duty() {
        for need in [35, 40, 55, 65, 85, 100] {
            for guess in [35, 65, 100] {
                let (mut failed, mut passed, mut steps) = (None, None, 0);
                while let Some(d) = next_duty(failed, passed, 35, guess) {
                    if d >= need { passed = Some(d) } else { failed = Some(d) }
                    steps += 1;
                    assert!(steps <= 8, "need {need}, guess {guess}");
                }
                let found: u8 = passed.unwrap();
                assert!(found >= need && found - need <= GRID, "need {need}, guess {guess}: {found}");
            }
        }
    }

    #[test]
    fn search_gives_up_if_full_speed_fails() {
        assert_eq!(next_duty(Some(100), None, 35, 60), None);
    }
}
