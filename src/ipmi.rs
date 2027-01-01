//! Minimal IPMI client on the Linux /dev/ipmi0 ioctl interface.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

#[repr(C)]
struct SysAddr {
    addr_type: libc::c_int,
    channel: libc::c_short,
    lun: u8,
}
#[repr(C)]
struct Msg {
    netfn: u8,
    cmd: u8,
    data_len: u16,
    data: *mut u8,
}
#[repr(C)]
struct Req {
    addr: *mut u8,
    addr_len: u32,
    msgid: libc::c_long,
    msg: Msg,
}
#[repr(C)]
struct Recv {
    recv_type: libc::c_int,
    addr: *mut u8,
    addr_len: u32,
    msgid: libc::c_long,
    msg: Msg,
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'i' as u64) << 8) | nr
}
const SEND_COMMAND: u64 = ioc(2, 13, size_of::<Req>());
const RECEIVE_MSG_TRUNC: u64 = ioc(3, 11, size_of::<Recv>());
const SYSTEM_INTERFACE: libc::c_int = 0x0c;
const BMC_CHANNEL: libc::c_short = 0x0f;
const RESPONSE: libc::c_int = 1;
const TIMEOUT: Duration = Duration::from_secs(2);

pub trait Transport {
    /// Send one request. Returns the completion code and the data after it.
    fn raw(&mut self, netfn: u8, lun: u8, cmd: u8, data: &[u8]) -> io::Result<(u8, Vec<u8>)>;

    /// Like `raw`, but a non-zero completion code is an error.
    fn call(&mut self, netfn: u8, lun: u8, cmd: u8, data: &[u8]) -> io::Result<Vec<u8>> {
        match self.raw(netfn, lun, cmd, data)? {
            (0, d) => Ok(d),
            (cc, _) => Err(io::Error::other(format!(
                "IPMI netfn {netfn:#04x} cmd {cmd:#04x}: completion code {cc:#04x}"
            ))),
        }
    }
}

pub struct Device {
    file: File,
    msgid: libc::c_long,
}

impl Device {
    pub fn open(path: &str) -> io::Result<Device> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Device { file, msgid: 0 })
    }
}

impl Transport for Device {
    fn raw(&mut self, netfn: u8, lun: u8, cmd: u8, data: &[u8]) -> io::Result<(u8, Vec<u8>)> {
        let fd = self.file.as_raw_fd();
        self.msgid = self.msgid.wrapping_add(1);
        let mut addr = SysAddr { addr_type: SYSTEM_INTERFACE, channel: BMC_CHANNEL, lun };
        let mut out = data.to_vec();
        let mut req = Req {
            addr: &mut addr as *mut SysAddr as *mut u8,
            addr_len: size_of::<SysAddr>() as u32,
            msgid: self.msgid,
            msg: Msg { netfn, cmd, data_len: out.len() as u16, data: out.as_mut_ptr() },
        };
        // SAFETY: req points to live buffers of the stated lengths.
        if unsafe { libc::ioctl(fd, SEND_COMMAND as _, &mut req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no reply from the BMC"));
            }
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut p, 1, left.as_millis() as libc::c_int + 1) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                continue;
            }
            let mut raddr = [0u8; 40];
            let mut buf = [0u8; 272];
            let mut recv = Recv {
                recv_type: 0,
                addr: raddr.as_mut_ptr(),
                addr_len: raddr.len() as u32,
                msgid: 0,
                msg: Msg { netfn: 0, cmd: 0, data_len: buf.len() as u16, data: buf.as_mut_ptr() },
            };
            // SAFETY: recv points to live buffers of the stated lengths.
            if unsafe { libc::ioctl(fd, RECEIVE_MSG_TRUNC as _, &mut recv) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // Skip events and late replies to requests that timed out.
            if recv.recv_type != RESPONSE || recv.msgid != self.msgid {
                continue;
            }
            let len = (recv.msg.data_len as usize).min(buf.len());
            if len == 0 {
                return Err(io::Error::other("empty reply from the BMC"));
            }
            return Ok((buf[0], buf[1..len].to_vec()));
        }
    }
}

/// Tyan OEM command: set one PWM channel to a fixed duty.
pub fn set_duty(t: &mut dyn Transport, channel: u8, duty: u8) -> io::Result<()> {
    t.call(0x2e, 0, 0x44, &[0xfd, 0x19, 0x00, channel, 0x01, duty.min(100)]).map(drop)
}

/// What we keep from a sensor data record.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorInfo {
    pub name: String,
    pub number: u8,
    pub lun: u8,
    format: u8,
    linear: u8,
    m: i32,
    b: i32,
    r_exp: i32,
    b_exp: i32,
}

fn signed(v: i32, bits: u32) -> i32 {
    (v << (32 - bits)) >> (32 - bits)
}

/// Parse a full sensor record (type 0x01). Other types have no analog value.
pub fn parse_sdr(r: &[u8]) -> Option<SensorInfo> {
    if r.len() < 48 || r[3] != 0x01 || r[5] != 0x20 {
        return None;
    }
    let len = (r[47] & 0x1f) as usize;
    let name = r.get(48..48 + len)?;
    Some(SensorInfo {
        name: String::from_utf8_lossy(name).trim_end_matches('\0').trim().to_string(),
        number: r[7],
        lun: r[6] & 0x03,
        format: r[20] >> 6,
        linear: r[23] & 0x7f,
        m: signed(r[24] as i32 | ((r[25] as i32 & 0xc0) << 2), 10),
        b: signed(r[26] as i32 | ((r[27] as i32 & 0xc0) << 2), 10),
        r_exp: signed((r[29] >> 4) as i32, 4),
        b_exp: signed((r[29] & 0x0f) as i32, 4),
    })
}

impl SensorInfo {
    pub fn convert(&self, raw: u8) -> Option<f64> {
        let x = match self.format {
            0 => raw as i32,
            1 if raw & 0x80 != 0 => -((!raw) as i32),
            1 => raw as i32,
            2 => raw as i8 as i32,
            _ => return None,
        };
        // Temperature and fan sensors on this BMC are linear.
        if self.linear != 0 {
            return None;
        }
        let v = self.m as f64 * x as f64 + self.b as f64 * 10f64.powi(self.b_exp);
        Some(v * 10f64.powi(self.r_exp))
    }

    /// `Ok(None)` means that the BMC has no reading for the sensor.
    pub fn read(&self, t: &mut dyn Transport) -> io::Result<Option<f64>> {
        let d = t.call(0x04, self.lun, 0x2d, &[self.number])?;
        if d.len() < 2 || d[1] & 0x20 != 0 || d[1] & 0x40 == 0 {
            return Ok(None);
        }
        Ok(self.convert(d[0]))
    }
}

/// Read the whole sensor data repository. Done one time, at startup.
pub fn scan_sensors(t: &mut dyn Transport) -> io::Result<Vec<SensorInfo>> {
    const STORAGE: u8 = 0x0a;
    const CHUNK: usize = 16;
    let mut found = Vec::new();
    let mut id: u16 = 0;
    for _ in 0..1024 {
        let mut attempt = 0;
        let (next, record) = loop {
            attempt += 1;
            match read_record(t, STORAGE, id, CHUNK) {
                Ok(v) => break v,
                // Another client that reads the repository cancels our reservation
                // (code 0xc5). Wait longer each time, so that it can finish.
                Err(e) if attempt >= 20 => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(50 * attempt)),
            }
        };
        found.extend(parse_sdr(&record));
        if next == 0xffff {
            return Ok(found);
        }
        id = next;
    }
    Err(io::Error::other("the sensor repository does not end"))
}

fn read_record(t: &mut dyn Transport, netfn: u8, id: u16, chunk: usize) -> io::Result<(u16, Vec<u8>)> {
    let r = t.call(netfn, 0, 0x22, &[])?;
    if r.len() < 2 {
        return Err(io::Error::other("short reservation reply"));
    }
    let mut get = |offset: usize, count: usize| -> io::Result<(u16, Vec<u8>)> {
        let i = id.to_le_bytes();
        let d = t.call(netfn, 0, 0x23, &[r[0], r[1], i[0], i[1], offset as u8, count as u8])?;
        if d.len() != count + 2 {
            return Err(io::Error::other("short sensor record reply"));
        }
        Ok((u16::from_le_bytes([d[0], d[1]]), d[2..].to_vec()))
    };
    let (next, mut record) = get(0, 5)?;
    let total = (5 + record[4] as usize).min(255);
    while record.len() < total {
        let n = chunk.min(total - record.len());
        record.extend(get(record.len(), n)?.1);
    }
    Ok((next, record))
}

#[cfg(test)]
pub fn test_sensor(name: &str, number: u8, m: i32) -> SensorInfo {
    SensorInfo { name: name.into(), number, lun: 0, format: 0, linear: 0, m, b: 0, r_exp: 0, b_exp: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, m: u8, units1: u8) -> Vec<u8> {
        let mut r = vec![0u8; 48];
        r[3] = 0x01;
        r[5] = 0x20;
        r[7] = 0x12;
        r[20] = units1;
        r[24] = m;
        r[47] = 0xc0 | name.len() as u8;
        r.extend(name.bytes());
        r
    }

    struct Reply(Vec<u8>);
    impl Transport for Reply {
        fn raw(&mut self, _: u8, _: u8, _: u8, _: &[u8]) -> io::Result<(u8, Vec<u8>)> {
            Ok((0, self.0.clone()))
        }
    }

    #[test]
    fn parses_and_converts() {
        let s = parse_sdr(&record("P0_UMC3_CH_C0", 1, 0)).unwrap();
        assert_eq!((s.name.as_str(), s.number), ("P0_UMC3_CH_C0", 0x12));
        assert_eq!(s.convert(40), Some(40.0));
        let fan = parse_sdr(&record("CPU_FAN", 60, 0)).unwrap();
        assert_eq!(fan.convert(23), Some(1380.0));
    }

    #[test]
    fn unavailable_reading_is_none() {
        let s = parse_sdr(&record("X", 1, 0)).unwrap();
        assert_eq!(s.read(&mut Reply(vec![40, 0xc0])).unwrap(), Some(40.0));
        assert_eq!(s.read(&mut Reply(vec![0, 0xe0])).unwrap(), None);
        assert_eq!(s.read(&mut Reply(vec![40, 0x00])).unwrap(), None);
        assert_eq!(s.read(&mut Reply(vec![])).unwrap(), None);
    }

    /// Cancels the reservation a number of times, as a second client does.
    struct Contended(u32);
    impl Transport for Contended {
        fn raw(&mut self, _: u8, _: u8, cmd: u8, d: &[u8]) -> io::Result<(u8, Vec<u8>)> {
            if cmd == 0x22 {
                return Ok((0, vec![1, 0]));
            }
            if self.0 > 0 {
                self.0 -= 1;
                return Ok((0xc5, vec![]));
            }
            let mut r = record("X", 1, 0);
            r[4] = (r.len() - 5) as u8;
            let (at, n) = (d[4] as usize, d[5] as usize);
            Ok((0, [&[0xff, 0xff], &r[at..at + n]].concat()))
        }
    }

    #[test]
    fn scan_survives_cancelled_reservations() {
        let found = scan_sensors(&mut Contended(8)).unwrap();
        assert_eq!(found[0].name, "X");
    }

    #[test]
    fn ioctl_numbers_match_linux() {
        if size_of::<libc::c_long>() == 8 {
            assert_eq!(SEND_COMMAND, 0x8028_690d);
            assert_eq!(RECEIVE_MSG_TRUNC, 0xc030_690b);
        }
    }
}
