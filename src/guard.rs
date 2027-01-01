//! Temperature watch for load and test runs. The BMC sometimes has no reading
//! for a DIMM for some seconds. That must not look like heat.

use std::time::{Duration, Instant};

/// Readings above a limit in sequence that stop a run.
const HOT_LIMIT: u32 = 3;
/// A sensor without a valid reading for this long stops a run.
pub const LOST_AFTER: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Sensor {
    name: String,
    group: usize,
    limit: f64,
    max_valid: f64,
    last: Option<(f64, Instant)>,
    hot: u32,
}

pub struct Guard {
    sensors: Vec<Sensor>,
    groups: usize,
    start: Instant,
}

impl Guard {
    /// `sensors`: name, group, stop temperature and highest plausible value.
    pub fn new(sensors: Vec<(String, usize, f64, f64)>, now: Instant) -> Self {
        let groups = sensors.iter().map(|s| s.1 + 1).max().unwrap_or(0);
        let sensors = sensors
            .into_iter()
            .map(|(name, group, limit, max_valid)| Sensor { name, group, limit, max_valid, last: None, hot: 0 })
            .collect();
        Guard { sensors, groups, start: now }
    }

    /// Take one reading of each sensor, in the order of `new`. Returns the reason
    /// to stop, if there is one.
    pub fn record(&mut self, readings: &[Option<f64>], now: Instant) -> Option<String> {
        let mut stop = None;
        for (s, r) in self.sensors.iter_mut().zip(readings) {
            match r.filter(|t| *t >= 1.0 && *t <= s.max_valid) {
                Some(t) => {
                    s.last = Some((t, now));
                    s.hot = if t >= s.limit { s.hot + 1 } else { 0 };
                    if s.hot >= HOT_LIMIT {
                        stop = Some(format!("{} is at {t:.0} C (limit {:.0} C)", s.name, s.limit));
                    }
                }
                None => {
                    let since = s.last.map_or(self.start, |l| l.1);
                    if now.duration_since(since) >= LOST_AFTER {
                        stop = Some(format!("{} has had no valid reading for 20 s", s.name));
                    }
                }
            }
        }
        stop
    }

    /// Hottest last good value of each group. `None` until every sensor has one.
    pub fn temps(&self) -> Option<Vec<f64>> {
        let mut out = vec![f64::MIN; self.groups];
        for s in &self.sensors {
            out[s.group] = out[s.group].max(s.last?.0);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(now: Instant) -> Guard {
        Guard::new(vec![("cpu".into(), 0, 80.0, 110.0), ("d0".into(), 1, 70.0, 105.0)], now)
    }

    #[test]
    fn short_dropout_keeps_the_last_value() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut g = guard(t0);
        assert_eq!(g.record(&[Some(40.0), Some(50.0)], at(0)), None);
        for s in [2, 4, 6, 8, 18] {
            assert_eq!(g.record(&[Some(40.0), None], at(s)), None);
        }
        assert_eq!(g.temps(), Some(vec![40.0, 50.0]));
        assert!(g.record(&[Some(40.0), Some(114.0)], at(20)).unwrap().contains("d0"));
    }

    #[test]
    fn heat_stops_after_three_readings() {
        let t0 = Instant::now();
        let mut g = guard(t0);
        assert_eq!(g.record(&[Some(40.0), Some(71.0)], t0), None);
        assert_eq!(g.record(&[Some(40.0), Some(71.0)], t0), None);
        assert!(g.record(&[Some(40.0), Some(71.0)], t0).unwrap().contains("limit 70"));
    }
}
