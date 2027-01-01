//! k10temp, systemd notification, signals and the instance lock.

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn find_k10temp() -> Result<PathBuf, String> {
    let root = "/sys/class/hwmon";
    let dirs = fs::read_dir(root).map_err(|e| format!("{root}: {e}"))?;
    for d in dirs.flatten() {
        let p = d.path();
        if fs::read_to_string(p.join("name")).is_ok_and(|n| n.trim() == "k10temp") {
            // temp1 is Tctl.
            return Ok(p.join("temp1_input"));
        }
    }
    Err("no k10temp device in /sys/class/hwmon".into())
}

pub fn read_millideg(path: &std::path::Path) -> Option<f64> {
    let v: i64 = fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some(v as f64 / 1000.0)
}

pub static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn catch_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores an atomic.
        unsafe { libc::signal(s, handler) };
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[cfg(target_os = "linux")]
pub fn notify(state: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Ok(path) = std::env::var("NOTIFY_SOCKET") else { return };
    let addr = match path.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(&path),
    };
    if let (Ok(a), Ok(s)) = (addr, UnixDatagram::unbound()) {
        let _ = s.send_to_addr(state.as_bytes(), &a);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn notify(_: &str) {}

/// Stops the daemon and calibration from running at the same time.
pub fn lock() -> io::Result<fs::File> {
    let f = fs::OpenOptions::new().create(true).write(true).truncate(false).open("/run/fanctld.lock")?;
    // SAFETY: valid file descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("another fanctld is running (stop the service first)"));
    }
    Ok(f)
}
