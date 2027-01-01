//! Change one PWM channel at a time and report which fans respond.

use crate::config::Config;
use crate::ipmi::{self, Device, SensorInfo};
use crate::{sys, Args};
use std::io::{BufRead, Write};
use std::time::Duration;

const LOW: u8 = 40;
const HIGH: u8 = 100;
const SETTLE_SECS: u64 = 10;
const CPU_ABORT_C: f64 = 70.0;

/// A fan responds if its speed changes by more than 15% and 150 RPM.
fn responds(high: Option<f64>, low: Option<f64>) -> bool {
    match (high, low) {
        (Some(h), Some(l)) => h - l > 150.0 && h - l > h * 0.15,
        _ => false,
    }
}

fn rpms(fans: &[SensorInfo], dev: &mut Device) -> Vec<Option<f64>> {
    fans.iter().map(|f| f.read(dev).ok().flatten()).collect()
}

/// Wait for the fans to settle. Returns an error if it is not safe to continue.
fn settle(temp: &std::path::Path) -> Result<(), String> {
    for _ in 0..SETTLE_SECS {
        std::thread::sleep(Duration::from_secs(1));
        if sys::stopping() {
            return Err("stopped by a signal".into());
        }
        match sys::read_millideg(temp) {
            Some(t) if t > 0.0 && t < CPU_ABORT_C => {}
            t => return Err(format!("CPU temperature is not safe: {t:?}")),
        }
    }
    Ok(())
}

pub fn run(a: &Args) -> Result<(), String> {
    println!(
        "Calibration sets channels {:?} one at a time to {HIGH}%, then {LOW}%, then {HIGH}%.\n\
         It takes about {} seconds. Tested channels stay at {HIGH}% after it.",
        a.channels,
        a.channels.len() as u64 * SETTLE_SECS * 2
    );
    if a.dry_run {
        println!("dry-run: nothing was changed.");
        return Ok(());
    }
    if !a.yes {
        print!("Type yes to continue: ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
        if line.trim() != "yes" {
            return Err("cancelled".into());
        }
    }
    // The config is optional here: calibration runs before it is final.
    let device = Config::load(&a.config).map(|c| c.device).unwrap_or_else(|_| "/dev/ipmi0".into());
    let _lock = sys::lock().map_err(|e| e.to_string())?;
    sys::catch_signals();
    let temp = sys::find_k10temp()?;
    let mut dev = Device::open(&device).map_err(|e| format!("{device}: {e}"))?;
    let fans: Vec<SensorInfo> = ipmi::scan_sensors(&mut dev)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|s| s.name.contains("FAN") && !s.name.starts_with("PSU"))
        .collect();
    let present: Vec<SensorInfo> =
        fans.into_iter().filter(|f| f.read(&mut dev).ok().flatten().is_some()).collect();
    if present.is_empty() {
        return Err("no fan has a reading".into());
    }

    let (hook_device, hook_channels) = (device.clone(), a.channels.clone());
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("{info}");
        let _ = crate::daemon::force_full(&hook_device, &hook_channels);
    }));

    let mut seen = vec![false; present.len()];
    let mut summary = Vec::new();
    let mut outcome = Ok(());
    for &ch in &a.channels {
        if let Err(e) = ipmi::set_duty(&mut dev, ch, HIGH) {
            println!("channel {ch:#04x}: rejected ({e})");
            continue;
        }
        let measured = settle(&temp).and_then(|_| {
            let high = rpms(&present, &mut dev);
            ipmi::set_duty(&mut dev, ch, LOW).map_err(|e| e.to_string())?;
            settle(&temp)?;
            Ok((high, rpms(&present, &mut dev)))
        });
        // Restore first, also after an error.
        if let Err(e) = ipmi::set_duty(&mut dev, ch, HIGH) {
            outcome = Err(format!("channel {ch:#04x}: restore failed: {e}"));
            break;
        }
        let (high, low) = match measured {
            Ok(v) => v,
            Err(e) => {
                outcome = Err(e);
                break;
            }
        };
        let mut hits = Vec::new();
        for (i, f) in present.iter().enumerate() {
            let (h, l) = (high[i], low[i]);
            println!(
                "channel {ch:#04x}: {:<10} {:>5.0} RPM at {HIGH}%, {:>5.0} RPM at {LOW}%",
                f.name,
                h.unwrap_or(f64::NAN),
                l.unwrap_or(f64::NAN)
            );
            if responds(h, l) {
                seen[i] = true;
                hits.push(f.name.clone());
            }
        }
        summary.push((ch, hits));
    }

    println!("\nResult:");
    for (ch, hits) in &summary {
        let list = if hits.is_empty() { "no fan responded".into() } else { hits.join(", ") };
        println!("  channel {ch:#04x}: {list}");
    }
    for (f, _) in present.iter().zip(&seen).filter(|(_, s)| !**s) {
        println!("  WARNING: {} did not respond to any tested channel", f.name);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_response() {
        assert!(responds(Some(1800.0), Some(700.0)));
        assert!(!responds(Some(560.0), Some(550.0)));
        assert!(!responds(None, Some(550.0)));
    }
}
