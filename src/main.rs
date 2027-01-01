mod config;
mod control;
mod daemon;
mod guard;
mod ipmi;
mod mapping;
mod stress;
mod sys;
mod tune;

const USAGE: &str = "usage: fanctld <command> [--config PATH]
  run [--dry-run]            control the fans
  sensors                    read the configured sensors and fans (read-only)
  map [--dry-run] [--min] [--channels 0,1,2]
                             find the fans on each PWM channel and save them
  stress [--cpu N] [--mem GIB] [--disk PATH] [--secs N]
                             load the host; stops if it gets too hot
  tune [--mem GIB] [--cpu N] [--disk PATH] [--dry-run]
                             measure the curves under load and propose new ones
  max                        set all fans to 100%";

pub struct Args {
    pub config: String,
    pub dry_run: bool,
    /// Also find the lowest duty of each fan.
    pub min: bool,
    pub channels: Vec<u8>,
    pub load: stress::Load,
}

fn parse_args() -> Result<(String, Args), String> {
    let mut it = std::env::args().skip(1);
    let cmd = it.next().ok_or(USAGE)?;
    let mut a = Args {
        config: config::DEFAULT_PATH.into(),
        dry_run: false,
        min: false,
        channels: mapping::ALL_CHANNELS.collect(),
        load: Default::default(),
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => a.config = it.next().ok_or("--config needs a path")?,
            "--dry-run" if cmd == "run" || cmd == "map" || cmd == "tune" => a.dry_run = true,
            "--min" if cmd == "map" => a.min = true,
            "--channels" if cmd == "map" => {
                let list = it.next().ok_or("--channels needs a list")?;
                a.channels = list
                    .split(',')
                    .map(|c| c.parse().map_err(|_| format!("bad channel: {c}")))
                    .collect::<Result<_, _>>()?;
            }
            "--cpu" | "--mem" | "--disk" | "--secs" if cmd == "stress" || cmd == "tune" => {
                let v = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
                let number = || match v.parse::<u64>() {
                    Ok(n) if n <= 100_000 => Ok(n),
                    _ => Err(format!("{arg}: bad number: {v}")),
                };
                match arg.as_str() {
                    "--cpu" => a.load.cpu = Some(number()?.min(1024) as usize),
                    "--mem" => a.load.mem_gib = number()?,
                    "--secs" => a.load.secs = number()?,
                    _ => a.load.disk = Some(v),
                }
            }
            _ => return Err(format!("bad argument: {arg}\n{USAGE}")),
        }
    }
    Ok((cmd, a))
}

fn main() {
    let result = parse_args().and_then(|(cmd, a)| match cmd.as_str() {
        "run" => daemon::run(&a),
        "sensors" => daemon::show_sensors(&a),
        "map" => mapping::run(&a),
        "stress" => stress::run(&a),
        "tune" => tune::run(&a),
        "max" => daemon::max(&a),
        _ => Err(USAGE.into()),
    });
    if let Err(e) = result {
        eprintln!("fanctld: {e}");
        std::process::exit(1);
    }
}
