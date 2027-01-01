//! Change one PWM channel at a time and record which fans respond.

use crate::config::{Config, FanCfg};
use crate::ipmi::{self, Device, SensorInfo, Transport};
use crate::{daemon, sys, Args};
use std::path::Path;
use std::time::Duration;

const LOW: u8 = 40;
const HIGH: u8 = 100;
const SETTLE_SECS: u32 = 10;
/// Mapping stops above this CPU or DIMM temperature.
pub const ABORT_C: f64 = 70.0;
/// Bad temperature checks in sequence before mapping stops.
const BAD_LIMIT: u32 = 3;
pub const ALL_CHANNELS: std::ops::Range<u8> = 0..8;
/// Duties for the lower bound search, from high to low.
const LOW_STEPS: [u8; 6] = [35, 30, 25, 20, 15, 10];
/// A fan below this speed has stalled or will soon. The BMC alarm is at 138 RPM.
const STALL_RPM: f64 = 300.0;

pub struct Outcome {
    /// Every channel that the BMC accepted, with the fans that responded.
    pub channels: Vec<(u8, Vec<String>)>,
    pub silent_fans: Vec<String>,
    /// Lowest duty at which all fans of a channel still turned.
    pub lowest: Vec<(u8, u8)>,
}

impl Outcome {
    /// All accepted channels are driven, also those where no fan responded.
    /// A header without a speed signal must not be left out.
    pub fn fans(&self) -> Vec<FanCfg> {
        self.channels
            .iter()
            .map(|(channel, hits)| FanCfg {
                name: if hits.is_empty() { format!("channel{channel}") } else { hits.join("+") },
                channel: *channel,
                groups: Vec::new(),
            })
            .collect()
    }

    /// Only a complete result is saved.
    pub fn complete(&self) -> bool {
        self.silent_fans.is_empty() && !self.channels.is_empty()
    }
}

/// A fan responds if its speed changes by more than 15% and 150 RPM.
fn responds(high: Option<f64>, low: Option<f64>) -> bool {
    match (high, low) {
        (Some(h), Some(l)) => h - l > 150.0 && h - l > h * 0.15,
        _ => false,
    }
}

fn set(dev: &mut dyn Transport, channel: u8, duty: u8) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..3 {
        match ipmi::set_duty(dev, channel, duty) {
            Ok(()) => return Ok(()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("channel {channel}: {last}"))
}

pub fn fan_sensors(dev: &mut dyn Transport) -> Result<Vec<SensorInfo>, String> {
    let all = ipmi::scan_sensors(dev).map_err(|e| format!("sensor scan: {e}"))?;
    Ok(all
        .into_iter()
        .filter(|s| s.name.contains("FAN") && !s.name.starts_with("PSU"))
        .filter(|s| s.read(dev).ok().flatten().is_some())
        .collect())
}

/// `check` waits about one second and returns false if a temperature is not safe.
pub fn map_channels(
    dev: &mut dyn Transport,
    fans: &[SensorInfo],
    channels: &[u8],
    find_lowest: bool,
    check: &mut dyn FnMut() -> bool,
) -> Result<Outcome, String> {
    if fans.is_empty() {
        return Err("no fan has a reading".into());
    }
    let mut bad = 0;
    let mut settle = || -> Result<(), String> {
        for _ in 0..SETTLE_SECS {
            let ok = check();
            if sys::stopping() {
                return Err("stopped by a signal".into());
            }
            bad = if ok { 0 } else { bad + 1 };
            if bad >= BAD_LIMIT {
                return Err(format!("a temperature is above {ABORT_C} C or cannot be read"));
            }
        }
        Ok(())
    };
    // Untested channels must not stay at the low BMC speed during the test.
    let accepted: Vec<u8> =
        channels.iter().copied().filter(|&c| set(dev, c, HIGH).is_ok()).collect();

    let mut out = Outcome { channels: Vec::new(), silent_fans: Vec::new(), lowest: Vec::new() };
    let mut seen = vec![false; fans.len()];
    for &ch in &accepted {
        let rpms = |dev: &mut dyn Transport,
                        settle: &mut dyn FnMut() -> Result<(), String>|
         -> Result<Vec<Option<f64>>, String> {
            settle()?;
            Ok(fans.iter().map(|f| f.read(dev).ok().flatten()).collect())
        };
        let measured = rpms(dev, &mut settle).and_then(|high| {
            set(dev, ch, LOW)?;
            Ok((high, rpms(dev, &mut settle)?))
        });
        // Restore first, also after an error.
        set(dev, ch, HIGH)?;
        let (high, low) = measured?;
        let mut hits = Vec::new();
        for (i, f) in fans.iter().enumerate() {
            if responds(high[i], low[i]) {
                seen[i] = true;
                hits.push(f.name.clone());
            }
        }
        let list = if hits.is_empty() { "no fan responded".into() } else { hits.join(", ") };
        println!("map: channel {ch}: {list}");
        if find_lowest && !hits.is_empty() {
            let mine: Vec<_> = fans.iter().filter(|f| hits.contains(&f.name)).collect();
            let found = lower_bound(dev, ch, &mine, &mut settle);
            // Full speed again, which also restarts a stalled fan.
            set(dev, ch, HIGH)?;
            if let Some(duty) = found? {
                out.lowest.push((ch, duty));
            }
        }
        out.channels.push((ch, hits));
    }
    out.silent_fans =
        fans.iter().zip(seen).filter(|(_, s)| !s).map(|(f, _)| f.name.clone()).collect();
    for f in &out.silent_fans {
        println!("map: WARNING: {f} did not respond to any channel");
    }
    Ok(out)
}

/// Decrease the duty of one channel until a fan stalls or the steps end.
fn lower_bound(
    dev: &mut dyn Transport,
    channel: u8,
    fans: &[&SensorInfo],
    settle: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Option<u8>, String> {
    let mut lowest = None;
    for duty in LOW_STEPS {
        set(dev, channel, duty)?;
        settle()?;
        let rpm: Vec<f64> =
            fans.iter().map(|f| f.read(dev).ok().flatten().unwrap_or(0.0)).collect();
        let list: Vec<String> =
            fans.iter().zip(&rpm).map(|(f, r)| format!("{} {r:.0} RPM", f.name)).collect();
        println!("map: channel {channel} at {duty}%: {}", list.join(", "));
        if rpm.iter().any(|r| *r < STALL_RPM) {
            break;
        }
        lowest = Some(duty);
    }
    match lowest {
        Some(d) => println!("map: channel {channel}: lowest duty that turns: {d}%"),
        None => println!("map: channel {channel}: stalls already at {}%", LOW_STEPS[0]),
    }
    Ok(lowest)
}

pub fn save(path: &str, fans: &[FanCfg]) -> Result<(), String> {
    let mut text = String::from("# Written by fanctld fan mapping. Delete to map the fans again.\n");
    for f in fans {
        text += &format!("[[fan]]\nname = \"{}\"\nchannel = {}\n", f.name.escape_default(), f.channel);
    }
    let path = Path::new(path);
    let tmp = path.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&tmp, &text)?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| format!("{}: {e}", path.display()))
}

/// The `map` command.
pub fn run(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    println!(
        "Fan mapping takes about {} seconds. Fan speeds will change.",
        a.channels.len() as u32 * SETTLE_SECS * 2
            + if a.min { 5 * LOW_STEPS.len() as u32 * SETTLE_SECS } else { 0 }
    );
    if a.dry_run {
        println!("dry-run: nothing was changed.");
        return Ok(());
    }
    let _lock = sys::lock().map_err(|e| e.to_string())?;
    sys::catch_signals();
    let (device, channels) = (cfg.device.clone(), a.channels.clone());
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("{info}");
        let _ = daemon::force_full(&device, &channels);
    }));
    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let groups = daemon::setup(&cfg, &mut dev)?;
    // A second handle, because `dev` is in use while the temperatures are read.
    let mut temps = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let fans = fan_sensors(&mut dev)?;
    let mut watch = daemon::Watch::new(&groups, &cfg, ABORT_C, ABORT_C);
    let outcome = map_channels(&mut dev, &fans, &a.channels, a.min, &mut || {
        std::thread::sleep(Duration::from_secs(1));
        watch.check(&groups, &mut temps).map(|why| eprintln!("map: {why}")).is_none()
    })?;
    if !outcome.complete() {
        return Err("fan mapping is not complete; the result was not saved".into());
    }
    save(&cfg.state_file, &outcome.fans())?;
    println!("Saved to {}. Tested channels are at {HIGH}%.", cfg.state_file);
    if !cfg.fans.is_empty() {
        println!("NOTE: the [[fan]] entries in {} override this result.", a.config);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io;

    /// Channels 0 to 2 exist. Channel N drives sensor N unless N is in `dead`.
    struct Bmc {
        duty: HashMap<u8, u8>,
        dead: Vec<u8>,
    }
    impl Transport for Bmc {
        fn raw(&mut self, netfn: u8, _: u8, _: u8, d: &[u8]) -> io::Result<(u8, Vec<u8>)> {
            if netfn == 0x2e {
                if d[3] > 2 {
                    return Ok((0xcc, vec![]));
                }
                self.duty.insert(d[3], d[5]);
                return Ok((0, vec![]));
            }
            let n = d[0];
            let set = self.duty.get(&n).filter(|_| !self.dead.contains(&n));
            let duty = set.copied().unwrap_or(50);
            // A fan stops below 20%.
            let duty = if duty < 20 { 0 } else { duty };
            Ok((0, vec![duty, 0xc0]))
        }
    }

    fn bmc(dead: &[u8]) -> (Bmc, Vec<SensorInfo>) {
        let fans = (0..3).map(|n| ipmi::test_sensor(&format!("FAN{n}"), n, 20)).collect();
        (Bmc { duty: HashMap::new(), dead: dead.to_vec() }, fans)
    }

    #[test]
    fn maps_channels_and_restores() {
        let (mut b, fans) = bmc(&[]);
        let o = map_channels(&mut b, &fans, &[0, 1, 2, 3], false, &mut || true).unwrap();
        assert!(o.complete());
        let names: Vec<_> = o.fans().into_iter().map(|f| (f.channel, f.name)).collect();
        assert_eq!(names, [(0, "FAN0".into()), (1, "FAN1".into()), (2, "FAN2".into())]);
        assert!(b.duty.values().all(|&d| d == HIGH));
    }

    #[test]
    fn finds_the_lower_bound_and_restores() {
        let (mut b, fans) = bmc(&[]);
        let o = map_channels(&mut b, &fans, &[0, 1, 2], true, &mut || true).unwrap();
        assert_eq!(o.lowest, [(0, 20), (1, 20), (2, 20)]);
        assert!(b.duty.values().all(|&d| d == HIGH));
    }

    #[test]
    fn silent_fan_keeps_channel_but_is_not_complete() {
        let (mut b, fans) = bmc(&[1]);
        let o = map_channels(&mut b, &fans, &[0, 1, 2], false, &mut || true).unwrap();
        assert!(!o.complete());
        assert_eq!(o.fans().len(), 3);
    }

    #[test]
    fn hot_system_stops_and_restores() {
        let (mut b, fans) = bmc(&[]);
        let mut n = 0;
        let r = map_channels(&mut b, &fans, &[0, 1, 2], false, &mut || {
            n += 1;
            n <= 10 // safe for the first wait only, so that one channel is LOW
        });
        assert!(r.is_err());
        assert!(b.duty.values().all(|&d| d == HIGH));
    }

    #[test]
    fn one_bad_check_is_tolerated() {
        let (mut b, fans) = bmc(&[]);
        let mut n = 0;
        let r = map_channels(&mut b, &fans, &[0], false, &mut || {
            n += 1;
            n != 5
        });
        assert!(r.is_ok());
    }

    #[test]
    fn saved_result_loads_again() {
        let path = std::env::temp_dir().join(format!("fanctld-test-{}.toml", std::process::id()));
        let path = path.to_str().unwrap();
        let (mut b, fans) = bmc(&[]);
        let o = map_channels(&mut b, &fans, &[0, 1, 2], false, &mut || true).unwrap();
        save(path, &o.fans()).unwrap();
        let loaded = crate::config::load_fans(path).unwrap();
        std::fs::remove_file(path).ok();
        assert_eq!(loaded.len(), 3);
        assert_eq!((loaded[2].channel, loaded[2].name.as_str()), (2, "FAN2"));
    }
}
