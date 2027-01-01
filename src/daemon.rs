use crate::config::{Config, Source};
use crate::control::{Event, Fan, Group, FULL};
use crate::ipmi::{self, Device, SensorInfo};
use crate::{sys, Args};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Used by `max` if the config cannot be read.
const FALLBACK_CHANNELS: std::ops::Range<u8> = 0..8;
const MAX_WRITE_FAILURES: u32 = 5;

/// Best effort: set every channel to full speed on a new file handle.
pub fn force_full(device: &str, channels: &[u8]) -> Result<(), String> {
    let mut dev = Device::open(device).map_err(|e| format!("{device}: {e}"))?;
    let mut failed = Vec::new();
    for &c in channels {
        if (0..3).all(|_| ipmi::set_duty(&mut dev, c, FULL).is_err()) {
            failed.push(c);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("could not set channels {failed:?} to 100%"))
    }
}

pub fn max(a: &Args) -> Result<(), String> {
    match Config::load(&a.config) {
        Ok(c) => {
            let channels: Vec<u8> = c.fans.iter().map(|f| f.channel).collect();
            force_full(&c.device, &channels)
        }
        Err(e) => {
            eprintln!("fanctld: {e}; using channels {FALLBACK_CHANNELS:?}");
            // Channels with no header can reject the command. That is not an error here.
            let _ = force_full("/dev/ipmi0", &FALLBACK_CHANNELS.collect::<Vec<_>>());
            Ok(())
        }
    }
}

enum Input {
    Hwmon(PathBuf),
    Ipmi(SensorInfo),
}

struct Live {
    name: String,
    poll: Duration,
    due: Duration,
    inputs: Vec<(String, Input)>,
    state: Group,
}

fn setup(cfg: &Config, dev: &mut Device) -> Result<Vec<Live>, String> {
    let sdr = if cfg.groups.iter().any(|g| g.source == Source::Ipmi) {
        ipmi::scan_sensors(dev).map_err(|e| format!("sensor scan: {e}"))?
    } else {
        Vec::new()
    };
    let mut live = Vec::new();
    for g in &cfg.groups {
        let inputs: Vec<(String, Input)> = match g.source {
            Source::K10temp => vec![("Tctl".into(), Input::Hwmon(sys::find_k10temp()?))],
            Source::Ipmi => g
                .sensors
                .iter()
                .map(|n| {
                    let s = sdr.iter().find(|s| &s.name == n);
                    let s = s.ok_or_else(|| format!("no IPMI sensor named {n}"))?;
                    Ok((n.clone(), Input::Ipmi(s.clone())))
                })
                .collect::<Result<_, String>>()?,
        };
        let state = Group::new(
            g.curve.clone(),
            inputs.len(),
            (1.0, g.max_valid_c),
            cfg.max_failures,
            cfg.hysteresis_c,
        );
        live.push(Live {
            name: g.name.clone(),
            poll: Duration::from_secs(g.poll_secs),
            due: Duration::ZERO,
            inputs,
            state,
        });
    }
    Ok(live)
}

fn read(input: &Input, dev: &mut Device) -> Result<f64, String> {
    match input {
        Input::Hwmon(p) => sys::read_millideg(p).ok_or_else(|| "read failed".into()),
        Input::Ipmi(s) => match s.read(dev) {
            Ok(Some(v)) => Ok(v),
            Ok(None) => Err("no reading".into()),
            Err(e) => Err(e.to_string()),
        },
    }
}

pub fn show_sensors(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    for g in setup(&cfg, &mut dev)? {
        for (name, input) in &g.inputs {
            match read(input, &mut dev) {
                Ok(v) => println!("{:<6} {name:<16} {v:.1} C", g.name),
                Err(e) => println!("{:<6} {name:<16} {e}", g.name),
            }
        }
    }
    for s in ipmi::scan_sensors(&mut dev).map_err(|e| e.to_string())? {
        if s.name.contains("FAN") && !s.name.starts_with("PSU") {
            if let Ok(Some(rpm)) = s.read(&mut dev) {
                println!("fan    {:<16} {rpm:.0} RPM", s.name);
            }
        }
    }
    Ok(())
}

pub fn run(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    let dry = a.dry_run;
    let channels: Vec<u8> = cfg.fans.iter().map(|f| f.channel).collect();
    sys::catch_signals();
    let _lock = if dry { None } else { Some(sys::lock().map_err(|e| e.to_string())?) };
    if !dry {
        let (device, ch) = (cfg.device.clone(), channels.clone());
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default(info);
            let _ = force_full(&device, &ch);
        }));
    }
    let result = control_loop(&cfg, dry);
    if !dry {
        // Reached on a signal and on every error.
        match force_full(&cfg.device, &channels) {
            Ok(()) => eprintln!("exit: all fans set to 100%"),
            Err(e) => eprintln!("exit: {e}"),
        }
    }
    result
}

fn control_loop(cfg: &Config, dry: bool) -> Result<(), String> {
    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let mut groups = setup(cfg, &mut dev)?;
    let mut fans: Vec<Fan> = cfg.fans.iter().map(|_| Fan::new(cfg.min_duty)).collect();
    let mut demand: Vec<f64> = vec![FULL as f64; groups.len()];
    let reassert = Duration::from_secs(cfg.reassert_secs);
    let start = Instant::now();
    let mut write_failures = 0;
    let mut ready = false;

    while !sys::stopping() {
        let now = start.elapsed();
        for (gi, g) in groups.iter_mut().enumerate() {
            if now < g.due {
                continue;
            }
            g.due = now + g.poll;
            for (i, (name, input)) in g.inputs.iter().enumerate() {
                let reading = read(input, &mut dev);
                let event = g.state.record(i, reading.as_ref().ok().copied());
                match &reading {
                    Err(e) => eprintln!("{name}: {e}"),
                    Ok(v) if !(*v >= 1.0 && *v <= cfg.groups[gi].max_valid_c) => {
                        eprintln!("{name}: implausible reading {v:.1} C")
                    }
                    Ok(_) => {}
                }
                match event {
                    Event::Failed => eprintln!("FAILSAFE: {name} failed; all fans to 100%"),
                    Event::Recovered => eprintln!("{name} recovered"),
                    Event::None => {}
                }
            }
            demand[gi] = g.state.demand();
        }

        // A failed sensor in any group sends every fan to full speed.
        let failsafe = groups.iter().any(|g| g.state.failed());
        let now = start.elapsed();
        for (fan, f) in fans.iter_mut().zip(&cfg.fans) {
            let target = groups
                .iter()
                .zip(&demand)
                .filter(|(g, _)| failsafe || f.groups.is_empty() || f.groups.contains(&g.name))
                .map(|(_, d)| *d)
                .fold(if failsafe { FULL as f64 } else { 0.0 }, f64::max);
            let duty = fan.step(target, now, cfg.ramp_down_pct_per_sec);
            if !fan.needs_write(duty, now, reassert) {
                continue;
            }
            let changed = fan.last_written() != Some(duty);
            if dry {
                if changed {
                    println!("dry-run: {} (channel {}) -> {duty}%", f.name, f.channel);
                }
                fan.wrote(duty, now);
                continue;
            }
            match ipmi::set_duty(&mut dev, f.channel, duty) {
                Ok(()) => {
                    write_failures = 0;
                    // Log only large steps, so that a slow ramp does not fill the journal.
                    if fan.last_written().is_none_or(|d| duty > d || duty / 10 != d / 10) {
                        println!("{} (channel {}) -> {duty}%", f.name, f.channel);
                    }
                    fan.wrote(duty, now);
                }
                Err(e) => {
                    write_failures += 1;
                    eprintln!("{} (channel {}): write failed: {e}", f.name, f.channel);
                    if write_failures >= MAX_WRITE_FAILURES {
                        return Err("too many write failures".into());
                    }
                }
            }
        }

        if !ready {
            sys::notify("READY=1");
            ready = true;
        }
        sys::notify("WATCHDOG=1");

        let next = groups.iter().map(|g| g.due).min().unwrap_or_default();
        std::thread::sleep(next.saturating_sub(start.elapsed()).max(Duration::from_millis(100)));
    }
    Ok(())
}

