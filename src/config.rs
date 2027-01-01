use crate::control::{FLOOR, FULL};
use serde::Deserialize;

pub const DEFAULT_PATH: &str = "/etc/fanctld.toml";

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "d_device")]
    pub device: String,
    #[serde(default = "d_floor")]
    pub min_duty: u8,
    #[serde(default = "d_hyst")]
    pub hysteresis_c: f64,
    #[serde(default = "d_ramp")]
    pub ramp_down_pct_per_sec: f64,
    #[serde(default = "d_reassert")]
    pub reassert_secs: u64,
    #[serde(default = "d_failures")]
    pub max_failures: u32,
    /// Where fan mapping saves the fan list.
    #[serde(default = "d_state")]
    pub state_file: String,
    #[serde(rename = "group")]
    pub groups: Vec<GroupCfg>,
    /// Empty means that fan mapping finds the fans.
    #[serde(rename = "fan", default)]
    pub fans: Vec<FanCfg>,
}

#[derive(Deserialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    K10temp,
    Ipmi,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct GroupCfg {
    pub name: String,
    pub source: Source,
    /// IPMI sensor names. Not used for k10temp.
    #[serde(default)]
    pub sensors: Vec<String>,
    pub poll_secs: u64,
    /// Readings above this are failures.
    pub max_valid_c: f64,
    /// The built-in curve for the source if not given.
    #[serde(default)]
    pub curve: Vec<(f64, u8)>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct FanCfg {
    pub name: String,
    pub channel: u8,
    /// Groups that drive this fan. Empty means all groups.
    #[serde(default)]
    pub groups: Vec<String>,
}

fn d_device() -> String {
    "/dev/ipmi0".into()
}
fn default_curve(source: Source) -> Vec<(f64, u8)> {
    match source {
        Source::K10temp => vec![(50.0, 40), (65.0, 60), (75.0, 80), (80.0, 100)],
        Source::Ipmi => vec![(45.0, 40), (55.0, 60), (65.0, 80), (70.0, 100)],
    }
}
fn d_state() -> String {
    "/var/lib/fanctld/fans.toml".into()
}
fn d_floor() -> u8 {
    FLOOR
}
fn d_hyst() -> f64 {
    3.0
}
fn d_ramp() -> f64 {
    1.0
}
fn d_reassert() -> u64 {
    60
}
fn d_failures() -> u32 {
    3
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    fan: Vec<FanCfg>,
}

/// Read the fan list that fan mapping saved.
impl GroupCfg {
    /// True if nobody has tuned or edited the curve of this group.
    pub fn uses_default_curve(&self) -> bool {
        self.curve == default_curve(self.source)
    }
}

/// Put new curves into the config text. Comments and other lines stay as they are.
pub fn with_curves(text: &str, curves: &[(String, Vec<(f64, u8)>)]) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    // Rewrite one table: the lines from one header to the next.
    let flush = |block: &mut Vec<&str>, out: &mut Vec<String>| {
        let name = block
            .first()
            .filter(|h| h.trim() == "[[group]]")
            .and_then(|_| {
                block.iter().find_map(|l| {
                    let (key, value) = l.split_once('=')?;
                    (key.trim() == "name").then(|| value.split('"').nth(1))?
                })
            });
        let curve = name.and_then(|n| curves.iter().find(|c| c.0 == n)).map(|c| &c.1);
        let Some(curve) = curve else {
            out.extend(block.drain(..).map(String::from));
            return;
        };
        let points: Vec<String> = curve.iter().map(|p| format!("[{}, {}]", p.0, p.1)).collect();
        let new = format!("curve = [{}]", points.join(", "));
        let (mut depth, mut inside, mut done) = (0i32, false, false);
        for line in block.drain(..) {
            let starts = !done && line.split_once('=').is_some_and(|(k, _)| k.trim() == "curve");
            if starts {
                inside = true;
                done = true;
                out.push(new.clone());
            }
            if inside {
                // An array can continue on more lines. Skip to its last bracket.
                let code = line.split('#').next().unwrap_or("");
                depth += code.matches('[').count() as i32 - code.matches(']').count() as i32;
                inside = depth > 0;
            } else {
                out.push(line.to_string());
            }
        }
        if !done {
            let end = out.iter().rposition(|l| !l.trim().is_empty() && !l.starts_with('#'));
            out.insert(end.map_or(out.len(), |i| i + 1), new);
        }
    };
    for line in text.lines() {
        let header = line.starts_with("[[") || (line.starts_with('[') && line.trim_end().ends_with(']'));
        if header && !block.is_empty() {
            flush(&mut block, &mut out);
        }
        block.push(line);
    }
    flush(&mut block, &mut out);
    let new = out.join("\n") + "\n";
    // Never write a file that does not load, or that lost a curve.
    let parsed = Config::parse(&new)?;
    for (name, curve) in curves {
        if !parsed.groups.iter().any(|g| &g.name == name && &g.curve == curve) {
            return Err(format!("could not put the curve of group {name} into the config"));
        }
    }
    Ok(new)
}

/// Replace the config file. The old one stays as PATH.bak.
pub fn apply_curves(path: &str, curves: &[(String, Vec<(f64, u8)>)]) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{path}: {e}");
    let text = std::fs::read_to_string(path).map_err(fail)?;
    let new = with_curves(&text, curves)?;
    std::fs::write(format!("{path}.bak"), &text).map_err(fail)?;
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, new).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

pub fn load_fans(path: &str) -> Option<Vec<FanCfg>> {
    let state: State = toml::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some(state.fan).filter(|f| !f.is_empty())
}

impl Config {
    pub fn load(path: &str) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        Config::parse(&text).map_err(|e| format!("{path}: {e}"))
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let mut c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        for g in c.groups.iter_mut().filter(|g| g.curve.is_empty()) {
            g.curve = default_curve(g.source);
        }
        c.check()?;
        Ok(c)
    }

    fn check(&self) -> Result<(), String> {
        let fail = |m: String| -> Result<(), String> { Err(m) };
        if !(FLOOR..=FULL).contains(&self.min_duty) {
            return fail(format!("min_duty must be {FLOOR} to {FULL}"));
        }
        if !(0.0..=20.0).contains(&self.hysteresis_c) {
            return fail("hysteresis_c must be 0 to 20".into());
        }
        if !(self.ramp_down_pct_per_sec > 0.0) {
            return fail("ramp_down_pct_per_sec must be more than 0".into());
        }
        if !(1..=600).contains(&self.reassert_secs) {
            return fail("reassert_secs must be 1 to 600".into());
        }
        if !(1..=10).contains(&self.max_failures) {
            return fail("max_failures must be 1 to 10".into());
        }
        if self.groups.is_empty() {
            return fail("add at least one [[group]]".into());
        }
        for g in &self.groups {
            let n = &g.name;
            if !(1..=10).contains(&g.poll_secs) {
                return fail(format!("group {n}: poll_secs must be 1 to 10"));
            }
            if !(g.max_valid_c > 1.0 && g.max_valid_c <= 125.0) {
                return fail(format!("group {n}: max_valid_c must be more than 1, at most 125"));
            }
            if g.source == Source::Ipmi && g.sensors.is_empty() {
                return fail(format!("group {n}: add sensor names"));
            }
            if g.curve.is_empty() || g.curve.iter().any(|p| !p.0.is_finite() || p.1 > FULL) {
                return fail(format!("group {n}: the curve is empty or out of range"));
            }
            if g.curve.windows(2).any(|w| w[1].0 <= w[0].0 || w[1].1 < w[0].1) {
                return fail(format!("group {n}: temperatures must rise and duty must not fall"));
            }
        }
        for (i, f) in self.fans.iter().enumerate() {
            if self.fans[..i].iter().any(|o| o.channel == f.channel) {
                return fail(format!("channel {} is listed two times", f.channel));
            }
            if let Some(g) = f.groups.iter().find(|g| !self.groups.iter().any(|x| &x.name == *g)) {
                return fail(format!("fan {}: unknown group {g}", f.name));
            }
        }
        // A group that drives no fan would be a silent loss of cooling.
        for g in self.groups.iter().filter(|_| !self.fans.is_empty()) {
            if !self.fans.iter().any(|f| f.groups.is_empty() || f.groups.contains(&g.name)) {
                return fail(format!("group {} drives no fan", g.name));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SHIPPED: &str = include_str!("../fanctld.toml");

    #[test]
    fn shipped_config_is_valid() {
        let c = Config::parse(SHIPPED).unwrap();
        assert_eq!(c.groups.len(), 2);
        assert!(c.fans.is_empty(), "the shipped config maps its own fans");
    }

    #[test]
    fn new_curves_replace_the_defaults_and_keep_comments() {
        let curves = vec![
            ("cpu".to_string(), vec![(40.0, 35), (57.0, 55), (80.0, 100)]),
            ("dimm".to_string(), vec![(40.0, 35), (58.0, 55), (70.0, 100)]),
        ];
        assert!(Config::parse(SHIPPED).unwrap().groups.iter().all(|g| g.uses_default_curve()));
        let new = with_curves(SHIPPED, &curves).unwrap();
        let c = Config::parse(&new).unwrap();
        assert!(c.groups.iter().all(|g| !g.uses_default_curve()));
        assert_eq!(c.groups[1].curve, curves[1].1);
        assert_eq!(new.lines().count(), SHIPPED.lines().count());
        assert!(new.contains("# fanctld configuration"));
    }

    #[test]
    fn curves_on_more_lines_or_not_present_are_handled() {
        let curves = vec![("dimm".to_string(), vec![(40.0, 35), (70.0, 100)])];
        let long = SHIPPED.replace(
            "curve = [[45, 40], [55, 60], [65, 80], [70, 100]]",
            "curve = [\n  [45, 40], # low\n  [70, 100],\n]",
        );
        assert!(!with_curves(&long, &curves).unwrap().contains("# low"));
        let none = SHIPPED.replace("curve = [[45, 40], [55, 60], [65, 80], [70, 100]]\n", "");
        assert!(with_curves(&none, &curves).is_ok());
        let unknown = vec![("gpu".to_string(), vec![(40.0, 35)])];
        assert!(with_curves(SHIPPED, &unknown).is_err());
    }

    #[test]
    fn curves_have_built_in_defaults() {
        let stripped: String =
            SHIPPED.lines().filter(|l| !l.starts_with("curve")).map(|l| format!("{l}\n")).collect();
        let (a, b) = (Config::parse(SHIPPED).unwrap(), Config::parse(&stripped).unwrap());
        assert!(a.groups.iter().zip(&b.groups).all(|(a, b)| a.curve == b.curve));
    }

    #[test]
    fn rejects_unsafe_values() {
        let low = format!("min_duty = 20\n{SHIPPED}");
        assert!(Config::parse(&low).unwrap_err().contains("min_duty"));
        let bad = SHIPPED.replace("[65, 80]", "[50, 80]");
        assert!(Config::parse(&bad).is_err());
        let typo = format!("hysterisis = 1\n{SHIPPED}");
        assert!(Config::parse(&typo).is_err());
    }
}
