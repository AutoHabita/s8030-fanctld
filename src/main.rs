mod config;
mod control;
mod daemon;
mod ipmi;
mod mapping;
mod sys;

const USAGE: &str = "usage: fanctld <command> [--config PATH]
  run [--dry-run]            control the fans
  sensors                    read the configured sensors and fans (read-only)
  map [--dry-run] [--channels 0,1,2]
                             find the fans on each PWM channel and save them
  max                        set all fans to 100%";

pub struct Args {
    pub config: String,
    pub dry_run: bool,
    pub channels: Vec<u8>,
}

fn parse_args() -> Result<(String, Args), String> {
    let mut it = std::env::args().skip(1);
    let cmd = it.next().ok_or(USAGE)?;
    let mut a = Args {
        config: config::DEFAULT_PATH.into(),
        dry_run: false,
        channels: mapping::ALL_CHANNELS.collect(),
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => a.config = it.next().ok_or("--config needs a path")?,
            "--dry-run" if cmd == "run" || cmd == "map" => a.dry_run = true,
            "--channels" if cmd == "map" => {
                let list = it.next().ok_or("--channels needs a list")?;
                a.channels = list
                    .split(',')
                    .map(|c| c.parse().map_err(|_| format!("bad channel: {c}")))
                    .collect::<Result<_, _>>()?;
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
        "max" => daemon::max(&a),
        _ => Err(USAGE.into()),
    });
    if let Err(e) = result {
        eprintln!("fanctld: {e}");
        std::process::exit(1);
    }
}
