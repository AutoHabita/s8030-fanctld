//! Pure control logic. No I/O, so that it can be tested.

use std::time::Duration;

/// No configuration can take a fan below this duty.
pub const FLOOR: u8 = 35;
pub const FULL: u8 = 100;

/// Linear interpolation between points. Flat outside the end points.
pub fn curve(points: &[(f64, u8)], t: f64) -> f64 {
    let (first, last) = (points[0], points[points.len() - 1]);
    if t <= first.0 {
        return first.1 as f64;
    }
    for w in points.windows(2) {
        let ((t0, d0), (t1, d1)) = (w[0], w[1]);
        if t <= t1 {
            return d0 as f64 + (d1 as f64 - d0 as f64) * (t - t0) / (t1 - t0);
        }
    }
    last.1 as f64
}

/// One fan change as `key=value` pairs, so that a script can read it. `temps`
/// holds all sensors, and `trigger` is an index into it.
pub fn log_line(
    prev: Option<u8>,
    duty: u8,
    failsafe: bool,
    trigger: usize,
    temps: &[(&str, Option<f64>)],
    fans: &[&str],
) -> String {
    let reason = match prev {
        _ if failsafe => "failsafe",
        None => "start",
        Some(p) if duty > p => "rise",
        Some(_) => "fall",
    };
    let value = |t: Option<f64>| t.map_or("none".into(), |t| format!("{t:.1}"));
    let prev = prev.map_or("none".into(), |p| p.to_string());
    let (name, temp) = temps[trigger];
    let mut line = format!(
        "fan duty={duty} prev={prev} reason={reason} trigger={name} trigger_c={}",
        value(temp)
    );
    for (name, temp) in temps {
        line += &format!(" {name}={}", value(*temp));
    }
    line + " fans=" + &fans.join(",")
}

#[derive(Default, Clone)]
struct Sensor {
    last_good: Option<f64>,
    failures: u32,
    good_streak: u32,
    failed: bool,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    None,
    Failed,
    Recovered,
}

pub struct Group {
    points: Vec<(f64, u8)>,
    min_valid: f64,
    max_valid: f64,
    max_failures: u32,
    /// Failures in sequence before a sensor has failed.
    fail_after: u32,
    hysteresis: f64,
    sensors: Vec<Sensor>,
    held: Option<f64>,
}

impl Group {
    pub fn new(
        points: Vec<(f64, u8)>,
        sensors: usize,
        valid: (f64, f64),
        max_failures: u32,
        hysteresis: f64,
    ) -> Self {
        Group {
            points,
            min_valid: valid.0,
            max_valid: valid.1,
            max_failures,
            fail_after: max_failures,
            hysteresis,
            sensors: vec![Sensor::default(); sensors],
            held: None,
        }
    }

    /// Wait for at least this many failures in sequence. A recovery still needs
    /// `max_failures` good readings.
    pub fn fail_after(&mut self, failures: u32) {
        self.fail_after = self.max_failures.max(failures);
    }

    /// Record one reading. `None` means that the read failed.
    /// A value outside the valid range also counts as a failure.
    pub fn record(&mut self, i: usize, reading: Option<f64>) -> Event {
        let (min, max, limit) = (self.min_valid, self.max_valid, self.max_failures);
        let s = &mut self.sensors[i];
        match reading.filter(|t| t.is_finite() && *t >= min && *t <= max) {
            Some(t) => {
                s.last_good = Some(t);
                s.failures = 0;
                s.good_streak = s.good_streak.saturating_add(1);
                if s.failed && s.good_streak >= limit {
                    s.failed = false;
                    return Event::Recovered;
                }
            }
            None => {
                s.good_streak = 0;
                s.failures = s.failures.saturating_add(1);
                if !s.failed && s.failures >= self.fail_after {
                    s.failed = true;
                    return Event::Failed;
                }
            }
        }
        Event::None
    }

    pub fn failed(&self) -> bool {
        self.sensors.iter().any(|s| s.failed)
    }

    /// The sensor that decides the demand: a failed one, else one that never
    /// gave a reading, else the hottest.
    pub fn trigger(&self) -> usize {
        let find = |f: fn(&Sensor) -> bool| self.sensors.iter().position(f);
        find(|s| s.failed).or_else(|| find(|s| s.last_good.is_none())).unwrap_or_else(|| {
            let temps = self.sensors.iter().map(|s| s.last_good.unwrap_or(f64::MIN));
            temps.enumerate().max_by(|a, b| a.1.total_cmp(&b.1)).map_or(0, |m| m.0)
        })
    }

    pub fn last_good(&self, i: usize) -> Option<f64> {
        self.sensors[i].last_good
    }

    /// Duty that this group asks for. Call after `record`.
    /// A sensor that never gave a good reading asks for full speed.
    pub fn demand(&mut self) -> f64 {
        let mut hottest = f64::MIN;
        for s in &self.sensors {
            match s.last_good {
                Some(t) => hottest = hottest.max(t),
                None => return FULL as f64,
            }
        }
        // Follow a rise at once. Follow a fall only after it is large enough.
        let held = match self.held {
            Some(h) if hottest < h && h - hottest < self.hysteresis => h,
            _ => hottest,
        };
        self.held = Some(held);
        curve(&self.points, held)
    }
}

pub struct Fan {
    current: Option<f64>,
    written: Option<(u8, Duration)>,
    updated: Duration,
    min_duty: u8,
}

impl Fan {
    pub fn new(min_duty: u8) -> Self {
        Fan {
            current: None,
            written: None,
            updated: Duration::ZERO,
            min_duty: min_duty.max(FLOOR),
        }
    }

    /// Move toward `target`: up at once, down at `ramp` percent per second.
    pub fn step(&mut self, target: f64, now: Duration, ramp: f64) -> u8 {
        let target = target.clamp(self.min_duty as f64, FULL as f64);
        let dt = now.saturating_sub(self.updated).as_secs_f64();
        let next = match self.current {
            Some(c) if target < c => (c - ramp * dt).max(target),
            _ => target,
        };
        self.current = Some(next);
        self.updated = now;
        next.ceil() as u8
    }

    /// True if the duty changed or the periodic reassert is due.
    pub fn needs_write(&self, duty: u8, now: Duration, reassert: Duration) -> bool {
        match self.written {
            Some((d, at)) => d != duty || now.saturating_sub(at) >= reassert,
            None => true,
        }
    }

    /// Call only after a successful write.
    pub fn wrote(&mut self, duty: u8, now: Duration) {
        self.written = Some((duty, now));
    }

    pub fn last_written(&self) -> Option<u8> {
        self.written.map(|w| w.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIMM: &[(f64, u8)] = &[(45.0, 40), (55.0, 60), (65.0, 80), (70.0, 100)];
    const CPU: &[(f64, u8)] = &[(50.0, 40), (65.0, 60), (75.0, 80), (80.0, 100)];

    #[test]
    fn a_longer_wait_before_failure_keeps_the_short_recovery() {
        let mut g = group(1);
        g.fail_after(5);
        g.record(0, Some(50.0));
        assert!((0..4).all(|_| g.record(0, None) == Event::None));
        assert_eq!(g.record(0, None), Event::Failed);
        assert!((0..2).all(|_| g.record(0, Some(50.0)) == Event::None));
        assert_eq!(g.record(0, Some(50.0)), Event::Recovered);
    }

    #[test]
    fn the_hottest_or_failed_sensor_is_the_trigger() {
        let mut g = group(2);
        g.record(0, Some(50.0));
        assert_eq!(g.trigger(), 1, "never read");
        g.record(1, Some(55.0));
        assert_eq!(g.trigger(), 1, "hottest");
        (0..3).for_each(|_| {
            g.record(0, None);
        });
        assert_eq!(g.trigger(), 0, "failed");
    }

    #[test]
    fn log_line_is_key_value_pairs() {
        let temps = [("Tctl", Some(35.12)), ("P0_UMC2_CH_D0", Some(42.0)), ("X", None)];
        assert_eq!(
            log_line(Some(42), 43, false, 1, &temps, &["CPU_FAN", "SYS_FAN_1"]),
            "fan duty=43 prev=42 reason=rise trigger=P0_UMC2_CH_D0 trigger_c=42.0 \
             Tctl=35.1 P0_UMC2_CH_D0=42.0 X=none fans=CPU_FAN,SYS_FAN_1"
        );
        assert!(log_line(None, 40, false, 0, &temps, &[]).contains("prev=none reason=start"));
        assert!(log_line(Some(40), 100, true, 2, &temps, &[]).contains("reason=failsafe trigger=X"));
    }

    fn group(n: usize) -> Group {
        Group::new(DIMM.to_vec(), n, (1.0, 105.0), 3, 3.0)
    }
    fn at(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn curve_points_and_ends() {
        for &(t, d) in DIMM {
            assert_eq!(curve(DIMM, t), d as f64);
        }
        for &(t, d) in CPU {
            assert_eq!(curve(CPU, t), d as f64);
        }
        assert_eq!(curve(DIMM, 20.0), 40.0);
        assert_eq!(curve(DIMM, 90.0), 100.0);
        assert_eq!(curve(DIMM, 50.0), 50.0);
        assert_eq!(curve(CPU, 77.5), 90.0);
    }

    #[test]
    fn hysteresis_holds_small_falls() {
        let mut g = group(1);
        g.record(0, Some(60.0));
        assert_eq!(g.demand(), 70.0);
        g.record(0, Some(58.0));
        assert_eq!(g.demand(), 70.0);
        g.record(0, Some(57.0));
        assert_eq!(g.demand(), 64.0);
        g.record(0, Some(58.0)); // rises are immediate
        assert_eq!(g.demand(), 66.0);
    }

    #[test]
    fn hottest_sensor_wins() {
        let mut g = group(2);
        g.record(0, Some(40.0));
        g.record(1, Some(65.0));
        assert_eq!(g.demand(), 80.0);
    }

    #[test]
    fn full_speed_until_every_sensor_reads() {
        let mut g = group(2);
        g.record(0, Some(40.0));
        g.record(1, None);
        assert_eq!(g.demand(), 100.0);
        g.record(1, Some(40.0));
        assert_eq!(g.demand(), 40.0);
    }

    #[test]
    fn zero_missing_and_implausible_are_failures() {
        for bad in [Some(0.0), None, Some(114.0), Some(-5.0), Some(f64::NAN)] {
            let mut g = group(1);
            g.record(0, Some(60.0));
            assert_eq!(g.record(0, bad), Event::None);
            assert_eq!(g.demand(), 70.0, "one bad read keeps the last value");
            assert_eq!(g.record(0, bad), Event::None);
            assert_eq!(g.record(0, bad), Event::Failed);
            assert!(g.failed());
        }
    }

    #[test]
    fn recovery_needs_repeated_good_reads() {
        let mut g = group(1);
        for _ in 0..3 {
            g.record(0, None);
        }
        assert_eq!(g.record(0, Some(40.0)), Event::None);
        assert_eq!(g.record(0, Some(40.0)), Event::None);
        assert!(g.failed());
        assert_eq!(g.record(0, Some(40.0)), Event::Recovered);
        assert!(!g.failed());
    }

    #[test]
    fn single_spike_does_not_trip() {
        let mut g = group(1);
        g.record(0, Some(40.0));
        g.record(0, Some(114.0));
        g.record(0, Some(55.0));
        assert!(!g.failed());
    }

    #[test]
    fn up_at_once_down_slowly() {
        let mut f = Fan::new(35);
        assert_eq!(f.step(40.0, at(0), 1.0), 40);
        assert_eq!(f.step(100.0, at(2), 1.0), 100);
        assert_eq!(f.step(40.0, at(4), 1.0), 98);
        assert_eq!(f.step(40.0, at(14), 1.0), 88);
        assert_eq!(f.step(40.0, at(500), 1.0), 40);
    }

    #[test]
    fn never_below_floor() {
        let mut f = Fan::new(0);
        assert_eq!(f.step(0.0, at(0), 1.0), FLOOR);
        assert_eq!(f.step(200.0, at(1), 1.0), FULL);
    }

    #[test]
    fn write_on_change_and_reassert() {
        let mut f = Fan::new(35);
        let r = at(60);
        assert!(f.needs_write(40, at(0), r));
        f.wrote(40, at(0));
        assert!(!f.needs_write(40, at(59), r));
        assert!(f.needs_write(41, at(1), r));
        assert!(f.needs_write(40, at(60), r));
    }
}
