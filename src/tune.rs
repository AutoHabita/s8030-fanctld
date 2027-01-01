//! Measure the current curves under load, find the lowest duty that holds the
//! limits, propose curves, and measure those under the same load.

use crate::config::{Config, Source};
use crate::control::{curve, Fan, Group, FULL};
use crate::ipmi::{self, Device, SensorInfo};
use crate::{daemon, mapping, stress, sys, Args};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Duties of the sweep, from high to low. The sweep ends at the first one
/// that does not hold the targets.
const SWEEP: [u8; 5] = [100, 70, 55, 45, 35];
/// Steady: no temperature moves more than 1 C in this time.
const STEADY_SECS: u64 = 300;
const MAX_STEP_SECS: u64 = 900;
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

/// Recent temperatures, to find the steady state.
#[derive(Default)]
struct Window(VecDeque<(u64, Vec<f64>)>);

impl Window {
    fn push(&mut self, secs: u64, temps: Vec<f64>) {
        self.0.push_back((secs, temps));
        // Keep one sample that is at least STEADY_SECS old.
        while self.0.len() > 1 && secs - self.0[1].0 >= STEADY_SECS {
            self.0.pop_front();
        }
    }

    fn steady(&self) -> bool {
        let (Some(first), Some(last)) = (self.0.front(), self.0.back()) else { return false };
        last.0 - first.0 >= STEADY_SECS
            && (0..last.1.len()).all(|i| {
                let values = self.0.iter().map(|s| s.1[i]);
                let (lo, hi) = values.fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(v), h.max(v)));
                hi - lo <= 1.0
            })
    }

    /// Mean of the last minute. It removes short CPU spikes.
    fn mean(&self) -> Vec<f64> {
        let Some(last) = self.0.back() else { return Vec::new() };
        let recent: Vec<_> = self.0.iter().filter(|s| last.0 - s.0 <= 60).collect();
        (0..last.1.len())
            .map(|i| recent.iter().map(|s| s.1[i]).sum::<f64>() / recent.len() as f64)
            .collect()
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
    rpm: Vec<f64>,
    watts: Option<f64>,
    secs: u64,
    end: End,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Steady,
    TimeLimit,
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

    /// Hold one mode until the temperatures are steady.
    fn step(&mut self, mode: Mode) -> Result<Measure, String> {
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
            let demand = match (&mode, &temps) {
                (Mode::Fixed(d), _) => *d as f64,
                (Mode::Curves(_), Some(t)) => control
                    .iter_mut()
                    .zip(t)
                    .map(|(g, t)| {
                        g.record(0, Some(*t));
                        g.demand()
                    })
                    .fold(0.0, f64::max),
                (Mode::Curves(_), None) => written.unwrap_or(FULL) as f64,
            };
            let duty = match mode {
                Mode::Fixed(d) => d,
                Mode::Curves(_) => fan.step(demand, now, self.ramp),
            };
            if written != Some(duty) {
                self.set_all(duty)?;
                written = Some(duty);
            }
            if let Some(t) = temps {
                window.push(now.as_secs(), t);
            }
            let end = if bad >= 3 {
                End::TooHot
            } else if window.steady() {
                End::Steady
            } else if now.as_secs() >= MAX_STEP_SECS {
                End::TimeLimit
            } else {
                if now.as_secs() / 60 > printed {
                    printed = now.as_secs() / 60;
                    println!("    {printed:>2} min  duty {duty}%  {}", self.show(&window.mean()));
                }
                continue;
            };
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
            if end == End::TooHot {
                self.set_all(FULL)?;
            }
            return Ok(Measure { duty, temps: window.mean(), rpm, watts, secs, end });
        }
    }

    fn show(&self, temps: &[f64]) -> String {
        let parts = self.groups.iter().zip(temps).map(|(g, t)| format!("{} {t:.0} C", g.name));
        parts.collect::<Vec<_>>().join("  ")
    }

    fn holds_targets(&self, m: &Measure) -> bool {
        m.end != End::TooHot && m.temps.iter().zip(&self.limits).all(|(t, l)| *t <= l.target)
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
    };
    let idle = rig.temps().ok_or("a sensor has no valid reading")?;
    let old: Vec<_> = cfg.groups.iter().map(|g| g.curve.clone()).collect();

    // Leave threads free for the memory load.
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let load = stress::Load {
        cpu: a.load.cpu.or(Some(cores.saturating_sub(8).max(1))),
        mem_gib: a.load.mem_gib,
        disk: a.load.disk.clone(),
        secs: 0,
    };
    println!("idle: {}", rig.show(&idle));
    let result = stress::with_load(&load, || tune(&mut rig, &idle, &old));
    let full = daemon::force_full(&cfg.device, &rig.channels);
    let (text, memory_errors) = result?;
    let text = text?;
    println!("{text}");
    let path = std::path::Path::new(&cfg.state_file).with_file_name("tune-report.txt");
    std::fs::write(&path, &text).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("Saved to {}. The config was not changed.", path.display());
    if memory_errors > 0 {
        return Err(format!("{memory_errors} memory errors during the load"));
    }
    full
}

fn tune(rig: &mut Rig, idle: &[f64], old: &[Vec<(f64, u8)>]) -> Result<String, String> {
    println!("[1/3] current curves");
    let before = rig.step(Mode::Curves(old))?;
    println!("[2/3] fixed duties");
    let mut best: Option<Measure> = None;
    let floor = rig.floor;
    for duty in SWEEP.into_iter().filter(|d| *d >= floor) {
        println!("  duty {duty}%");
        let m = rig.step(Mode::Fixed(duty))?;
        println!("  duty {duty}%: {}  ({:?}, {} s)", rig.show(&m.temps), m.end, m.secs);
        if !rig.holds_targets(&m) {
            break;
        }
        best = Some(m);
    }
    let best = best.ok_or("even 100% does not hold the targets; no curve is proposed")?;
    let new: Vec<_> = (0..idle.len())
        .map(|i| propose(idle[i], best.temps[i], best.duty, rig.floor, rig.limits[i]))
        .collect();
    println!("[3/3] proposed curves");
    // Start from the high side, so that the ramp comes down to the resting point.
    rig.set_all(FULL)?;
    let after = rig.step(Mode::Curves(&new))?;
    let mut text = report(rig, idle, &before, &after, old, &new);
    if !rig.holds_targets(&after) {
        text += "\nWARNING: the new curves did not hold the targets. Do not use them.\n";
    }
    Ok(text)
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

    #[test]
    fn steady_needs_time_and_small_change() {
        let mut w = Window::default();
        for s in 0..STEADY_SECS {
            w.push(s, vec![50.0]);
        }
        assert!(!w.steady(), "not long enough");
        w.push(STEADY_SECS, vec![51.0]);
        assert!(w.steady());
        w.push(STEADY_SECS + 2, vec![53.0]);
        assert!(!w.steady(), "temperature moved");
    }
}
