//! Load generator for CPU, memory and disk, so that no other tool is necessary.

use crate::config::Config;
use crate::ipmi::Device;
use crate::{daemon, sys, Args};
use std::fs::{File, OpenOptions};
use std::hint::black_box;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const CPU_STOP_C: f64 = 80.0;
const DIMM_STOP_C: f64 = 70.0;
/// Bad temperature checks in sequence before the load stops.
const BAD_LIMIT: u32 = 3;
/// Memory that the load leaves free.
const RESERVE: u64 = 4 * GIB;
const MEM_THREADS: usize = 8;
const BLOCK: usize = 1 << 20;

pub struct Load {
    pub cpu: Option<usize>,
    pub mem_gib: u64,
    pub disk: Option<String>,
    pub secs: u64,
}

impl Default for Load {
    fn default() -> Self {
        Load { cpu: None, mem_gib: 0, disk: None, secs: 300 }
    }
}

/// Floating-point multiply and add on independent values.
#[inline(always)]
fn fma_rounds(v: &mut [f64; 48]) {
    for _ in 0..10_000 {
        for x in v.iter_mut() {
            *x = x.mul_add(0.999_999, 0.000_001);
        }
        black_box(&mut *v);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn fma_avx2(v: &mut [f64; 48]) {
    fma_rounds(v)
}

fn cpu_worker(stop: &AtomicBool) {
    let mut v = [1.5f64; 48];
    #[cfg(target_arch = "x86_64")]
    let wide = std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma");
    while !stop.load(Ordering::Relaxed) {
        #[cfg(target_arch = "x86_64")]
        if wide {
            // SAFETY: the CPU has these features.
            unsafe { fma_avx2(&mut v) };
            continue;
        }
        fma_rounds(&mut v);
    }
    black_box(v);
}

/// Write a pattern, read it back, and count the words that differ.
fn mem_pass(buf: &mut [u64], seed: u64) -> u64 {
    for (i, w) in buf.iter_mut().enumerate() {
        *w = seed ^ i as u64;
    }
    let buf = black_box(buf);
    buf.iter().enumerate().filter(|(i, w)| **w != seed ^ *i as u64).count() as u64
}

fn mem_worker(words: usize, stop: &AtomicBool, errors: &AtomicU64) {
    let mut buf = vec![0u64; words];
    let mut seed = 0x5555_5555_5555_5555u64;
    while !stop.load(Ordering::Relaxed) {
        // Small parts, so that a stop request takes effect quickly.
        for part in buf.chunks_mut(8 * BLOCK) {
            errors.fetch_add(mem_pass(part, seed), Ordering::Relaxed);
            if stop.load(Ordering::Relaxed) {
                return;
            }
        }
        seed = !seed;
    }
}

/// A block with the alignment that direct I/O needs.
#[repr(C, align(4096))]
#[derive(Clone)]
struct Page([u8; 4096]);

fn block() -> Vec<Page> {
    vec![Page([0; 4096]); BLOCK / 4096]
}

fn bytes(b: &mut [Page]) -> &mut [u8] {
    // SAFETY: Page is a plain byte array with no padding.
    unsafe { std::slice::from_raw_parts_mut(b.as_mut_ptr().cast(), size_of_val(b)) }
}

/// Open a drive or a file for reading. The load never writes to a disk,
/// because writes wear out an SSD. Returns the number of whole blocks.
fn open_disk(path: &str) -> io::Result<(File, u64)> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_DIRECT;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    let open = |flags| OpenOptions::new().read(true).custom_flags(flags).open(path);
    // Some file systems refuse direct I/O.
    let mut file = open(flags).or_else(|_| {
        eprintln!("stress: no direct I/O here; the disk load can be small because of the cache");
        open(0)
    })?;
    // The metadata of a drive shows no size, so seek to the end.
    let blocks = file.seek(SeekFrom::End(0))? / BLOCK as u64;
    if blocks == 0 {
        return Err(io::Error::other("smaller than 1 MiB; give a drive or a large file"));
    }
    Ok((file, blocks))
}

fn disk_worker(file: &File, blocks: u64, first: u64, stop: &AtomicBool) -> io::Result<()> {
    let mut b = block();
    let mut n = first;
    while !stop.load(Ordering::Relaxed) {
        file.read_exact_at(bytes(&mut b), (n % blocks) * BLOCK as u64)?;
        n += 1;
    }
    Ok(())
}

fn mem_available() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    line.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb * 1024)
}

fn fits(want: u64, free: Option<u64>, what: &str) -> Result<(), String> {
    match free {
        Some(f) if want.saturating_add(RESERVE) <= f => Ok(()),
        Some(f) => Err(format!("not enough {what}: {} GiB free, {} GiB must stay free", f / GIB, RESERVE / GIB)),
        None => Err(format!("cannot read the free {what}")),
    }
}

/// Run `body` while the load is on. Returns its result and the memory errors.
pub fn with_load<R>(load: &Load, body: impl FnOnce() -> R) -> Result<(R, u64), String> {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let cpu = load.cpu.unwrap_or(cores);
    if load.mem_gib > 0 {
        fits(load.mem_gib.saturating_mul(GIB), mem_available(), "memory")?;
    }
    let disk = match &load.disk {
        Some(path) => Some(open_disk(path).map_err(|e| format!("{path}: {e}"))?),
        None => None,
    };
    println!(
        "load: {cpu} CPU threads, {} GiB memory, disk {}",
        load.mem_gib,
        if disk.is_some() { "read-only" } else { "off" },
    );
    let stop = AtomicBool::new(false);
    let errors = AtomicU64::new(0);
    let result = std::thread::scope(|s| {
        let (stop, errors) = (&stop, &errors);
        for _ in 0..cpu {
            s.spawn(move || cpu_worker(stop));
        }
        if load.mem_gib > 0 {
            let words = (load.mem_gib * GIB / 8) as usize / MEM_THREADS;
            for _ in 0..MEM_THREADS {
                s.spawn(move || mem_worker(words, stop, errors));
            }
        }
        if let Some((file, blocks)) = &disk {
            for i in 0..4 {
                s.spawn(move || {
                    if let Err(e) = disk_worker(file, *blocks, i * blocks / 4, stop) {
                        eprintln!("stress: disk read failed: {e}");
                    }
                });
            }
        }
        let result = body();
        stop.store(true, Ordering::Relaxed);
        result
    });
    Ok((result, errors.load(Ordering::Relaxed)))
}

pub fn run(a: &Args) -> Result<(), String> {
    let cfg = Config::load(&a.config)?;
    let load = &a.load;
    sys::catch_signals();
    let mut dev = Device::open(&cfg.device).map_err(|e| format!("{}: {e}", cfg.device))?;
    let groups = daemon::setup(&cfg, &mut dev)?;
    if !daemon::temps_below(&groups, &mut dev, CPU_STOP_C, DIMM_STOP_C) {
        return Err("a temperature is already too high or cannot be read".into());
    }
    println!("stress: {} s. Ctrl-C stops it.", load.secs);
    let (result, errors) = with_load(load, || {
        let start = Instant::now();
        let (mut bad, mut ticks) = (0, 0);
        while start.elapsed().as_secs() < load.secs && !sys::stopping() {
            std::thread::sleep(Duration::from_secs(1));
            let ok = daemon::temps_below(&groups, &mut dev, CPU_STOP_C, DIMM_STOP_C);
            bad = if ok { 0 } else { bad + 1 };
            if bad >= BAD_LIMIT {
                return Err(format!(
                    "stopped: CPU above {CPU_STOP_C} C, DIMM above {DIMM_STOP_C} C, or no reading"
                ));
            }
            ticks += 1;
            if ticks % 10 == 0 {
                println!("{:>4} s  {}", start.elapsed().as_secs(), daemon::summary(&groups, &mut dev));
            }
        }
        Ok(())
    })?;
    if load.mem_gib > 0 {
        println!("stress: {errors} memory errors");
    }
    if errors > 0 {
        return Err("memory errors found".into());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_pass_finds_no_errors_in_good_memory() {
        let mut buf = vec![0; 4096];
        assert_eq!(mem_pass(&mut buf, 7), 0);
        assert_eq!(buf[3], 7 ^ 3);
    }

    #[test]
    fn workers_stop_on_request() {
        let stop = AtomicBool::new(true);
        cpu_worker(&stop);
        mem_worker(1024, &stop, &AtomicU64::new(0));
    }

    #[test]
    fn disk_load_does_not_change_the_target() {
        let path = std::env::temp_dir().join(format!("fanctld-disk-{}", std::process::id()));
        let data = vec![0x5a; 2 * BLOCK + 100];
        std::fs::write(&path, &data).unwrap();
        let (file, blocks) = open_disk(path.to_str().unwrap()).unwrap();
        assert_eq!(blocks, 2);
        let mut b = block();
        assert!(file.write_at(bytes(&mut b), 0).is_err(), "must be read-only");
        file.read_exact_at(bytes(&mut b), BLOCK as u64).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn keeps_a_reserve() {
        assert!(fits(GIB, Some(6 * GIB), "memory").is_ok());
        assert!(fits(3 * GIB, Some(6 * GIB), "memory").is_err());
        assert!(fits(u64::MAX, Some(6 * GIB), "memory").is_err());
        assert!(fits(GIB, None, "memory").is_err());
    }
}
