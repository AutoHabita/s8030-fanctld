use crate::mapping::{self, ALL_CHANNELS};
use crate::config::{self, Config, FanCfg, Source};
use crate::control::{log_line, Event, Fan, Group, FULL};
use crate::guard::Guard;
use crate::ipmi::{self, Device, SensorInfo};
use crate::{sys, Args};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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

/// Fans from the config, or else from the saved fan map.
fn known_fans(cfg: &Config) -> Option<Vec<FanCfg>> {
    if cfg.fans.is_empty() {
        config::load_fans(&cfg.state_file)
    } else {
        Some(cfg.fans.clone())
    }
}

/// Channels to set to 100%. All of them if the fans are not known.
pub fn safe_channels(cfg: &Config) -> Vec<u8> {
    match known_fans(cfg) {
        Some(f) => f.iter().map(|f| f.channel).collect(),
        None => ALL_CHANNELS.collect(),
    }
}

pub fn max(a: &Args) -> Result<(), String> {
    match Config::load(&a.config) {
        Ok(c) => match known_fans(&c) {
            Some(_) => force_full(&c.device, &safe_channels(&c)),
            None => {
                // Channels with no header can reject the command. That is not an error here.
                let _ = force_full(&c.device, &safe_channels(&c));
                Ok(())
            }
        },
        Err(e) => {
            eprintln!("fanctld: {e}; using channels {ALL_CHANNELS:?}");
            let _ = force_full("/dev/ipmi0", &ALL_CHANNELS.collect::<Vec<_>>());
            Ok(())
        }
    }
}

enum Input {
    Hwmon(PathBuf),
    Ipmi(SensorInfo),
}

pub struct Live {
    pub name: String,
    poll: Duration,
    due: Duration,
    inputs: Vec<(String, Input)>,
    state: Group,
}

pub fn setup(cfg: &Config, dev: &mut Device) -> Result<Vec<Live>, String> {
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

/// Watches all sensors of all groups. `limit` gives the stop temperature for the
/// CPU and for the DIMMs.
pub struct Watch {
    guard: Guard,
}

impl Watch {
    pub fn new(groups: &[Live], cfg: &Config, cpu: f64, dimm: f64) -> Watch {
        let mut sensors = Vec::new();
        for (i, (g, c)) in groups.iter().zip(&cfg.groups).enumerate() {
            for (name, input) in &g.inputs {
                let limit = match input {
                    Input::Hwmon(_) => cpu,
                    Input::Ipmi(_) => dimm,
                };
                sensors.push((name.clone(), i, limit, c.max_valid_c));
            }
        }
        Watch { guard: Guard::new(sensors, Instant::now()) }
    }

    /// Read every sensor. Returns the reason to stop, if there is one.
    pub fn check(&mut self, groups: &[Live], dev: &mut Device) -> Option<String> {
        let readings: Vec<Option<f64>> =
            groups.iter().flat_map(|g| &g.inputs).map(|(_, i)| read(i, dev).ok()).collect();
        self.guard.record(&readings, Instant::now())
    }

    /// Hottest last good value of each group.
    pub fn temps(&self) -> Option<Vec<f64>> {
        self.guard.temps()
    }
}

/// The hottest reading of each group, for one line of output.
pub fn summary(groups: &[Live], dev: &mut Device) -> String {
    let part = |g: &Live, dev: &mut Device| {
        let t = g.inputs.iter().filter_map(|(_, i)| read(i, dev).ok()).fold(f64::NAN, f64::max);
        format!("{} {t:.0} C", g.name)
    };
    groups.iter().map(|g| part(g, dev)).collect::<Vec<_>>().join("  ")
}

/// Tuning leaves the curve of a cool group as it is. So warn only if no group
/// has a tuned or edited curve.
fn warn_default_curves(cfg: &Config) {
    if cfg.groups.iter().all(|g| g.uses_default_curve()) {
        eprintln!("WARNING: all groups still use the default curves. Run \"fanctld tune\" to fit them to this host.");
    }
}

pub fn show_sensors(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    warn_default_curves(&cfg);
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
    warn_default_curves(&cfg);
    sys::catch_signals();
    let _lock = if dry { None } else { Some(sys::lock().map_err(|e| e.to_string())?) };
    if !dry {
        // Before mapping the channels are not known, so use all of them.
        let (device, ch) = (cfg.device.clone(), safe_channels(&cfg));
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default(info);
            let _ = force_full(&device, &ch);
        }));
    }
    let result = control_loop(&cfg, dry);
    if !dry {
        // Reached on a signal and on every error.
        match force_full(&cfg.device, &safe_channels(&cfg)) {
            Ok(()) => eprintln!("exit: all fans set to 100%"),
            Err(e) => eprintln!("exit: {e}"),
        }
    }
    result
}

fn unnamed(channels: Vec<u8>) -> Vec<FanCfg> {
    let channels = channels.into_iter().map(|c| (c, Vec::new())).collect();
    mapping::Outcome { channels, silent_fans: Vec::new(), lowest: Vec::new() }.fans()
}

/// Every channel that the BMC accepts. A rejected channel would cause write failures.
fn usable_channels(dev: &mut Device) -> Vec<FanCfg> {
    let ok: Vec<u8> = ALL_CHANNELS.filter(|&c| ipmi::set_duty(dev, c, FULL).is_ok()).collect();
    unnamed(if ok.is_empty() { ALL_CHANNELS.collect() } else { ok })
}

/// First start: map the fans, and save the result if it is complete.
/// If mapping fails, every channel follows the curves.
fn find_fans(cfg: &Config, dry: bool, dev: &mut Device, groups: &[Live]) -> Result<Vec<FanCfg>, String> {
    if dry {
        println!("dry-run: no saved fan list; the daemon would map the fans now");
        return Ok(unnamed(ALL_CHANNELS.collect()));
    }
    println!("no saved fan list; mapping the fans");
    // Mapping takes longer than the start timeout.
    sys::notify("READY=1");
    let sensors = mapping::fan_sensors(dev)?;
    let mut temps = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let channels: Vec<u8> = ALL_CHANNELS.collect();
    let mut watch = Watch::new(groups, cfg, mapping::ABORT_C, mapping::ABORT_C);
    let result = mapping::map_channels(dev, &sensors, &channels, false, &mut || {
        std::thread::sleep(Duration::from_secs(1));
        sys::notify("WATCHDOG=1");
        watch.check(groups, &mut temps).map(|why| eprintln!("map: {why}")).is_none()
    });
    match result {
        Ok(o) if o.complete() => {
            let fans = o.fans();
            if let Err(e) = mapping::save(&cfg.state_file, &fans) {
                eprintln!("cannot save the fan map: {e}");
            }
            Ok(fans)
        }
        Ok(_) => {
            eprintln!("fan mapping is not complete; all channels follow the curves");
            Ok(usable_channels(dev))
        }
        Err(e) => {
            eprintln!("fan mapping failed: {e}; all channels follow the curves");
            Ok(usable_channels(dev))
        }
    }
}

fn control_loop(cfg: &Config, dry: bool) -> Result<(), String> {
    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let mut groups = setup(cfg, &mut dev)?;
    let fan_cfg = match known_fans(cfg) {
        Some(f) => f,
        None => find_fans(cfg, dry, &mut dev, &groups)?,
    };
    let mut fans: Vec<Fan> = fan_cfg.iter().map(|_| Fan::new(cfg.min_duty)).collect();
    let mut demand: Vec<f64> = vec![FULL as f64; groups.len()];
    let reassert = Duration::from_secs(cfg.reassert_secs);
    let start = Instant::now();
    let mut write_failures = 0;
    // The duty in the last log line of each fan.
    let mut logged: Vec<Option<u8>> = vec![None; fans.len()];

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
        // Fans that changed in the same way share one log line.
        let mut changes: Vec<((Option<u8>, u8, usize), Vec<&str>)> = Vec::new();
        for (i, (fan, f)) in fans.iter_mut().zip(&fan_cfg).enumerate() {
            // The group that asks for the most decides this fan.
            let (mut target, mut decider) = (0.0, 0);
            for (gi, (g, d)) in groups.iter().zip(&demand).enumerate() {
                let applies = failsafe || f.groups.is_empty() || f.groups.contains(&g.name);
                let leads = if failsafe { g.state.failed() } else { *d > target };
                if applies && leads {
                    (target, decider) = (*d, gi);
                }
            }
            if failsafe {
                target = FULL as f64;
            }
            let duty = fan.step(target, now, cfg.ramp_down_pct_per_sec);
            if !fan.needs_write(duty, now, reassert) {
                continue;
            }
            if !dry {
                if let Err(e) = ipmi::set_duty(&mut dev, f.channel, duty) {
                    write_failures += 1;
                    eprintln!("{} (channel {}): write failed: {e}", f.name, f.channel);
                    if write_failures >= MAX_WRITE_FAILURES {
                        return Err("too many write failures".into());
                    }
                    continue;
                }
                write_failures = 0;
            }
            // Log each rise. During a slow fall, log only each 10% step and the
            // end, so that the ramp does not fill the journal.
            let rest = duty == target.max(cfg.min_duty as f64).ceil() as u8;
            let step = fan.last_written().is_none_or(|d| duty > d || duty / 10 != d / 10);
            if step || (rest && logged[i] != Some(duty)) {
                let key = (logged[i].replace(duty), duty, decider);
                match changes.iter_mut().find(|c| c.0 == key) {
                    Some(c) => c.1.push(&f.name),
                    None => changes.push((key, vec![&f.name])),
                }
            }
            fan.wrote(duty, now);
        }
        for ((prev, duty, decider), names) in changes {
            let mut temps = Vec::new();
            let mut trigger = 0;
            for (gi, g) in groups.iter().enumerate() {
                if gi == decider {
                    trigger = temps.len() + g.state.trigger();
                }
                let inputs = g.inputs.iter().enumerate();
                temps.extend(inputs.map(|(i, (name, _))| (name.as_str(), g.state.last_good(i))));
            }
            let line = log_line(prev, duty, failsafe, trigger, &temps, &names);
            println!("{}{line}", if dry { "dry-run: " } else { "" });
        }

        sys::notify("READY=1"); // systemd ignores repeats
        sys::notify("WATCHDOG=1");

        let next = groups.iter().map(|g| g.due).min().unwrap_or_default();
        std::thread::sleep(next.saturating_sub(start.elapsed()).max(Duration::from_millis(100)));
    }
    Ok(())
}

