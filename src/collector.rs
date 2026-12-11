use crate::model::{Interface, Metrics, Process, Reading, Sample};
use chrono::Utc;
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MICROS_PER_SECOND: i64 = 1_000_000;
const SUSPEND_TOLERANCE_US: i64 = 20_000;
const CLOCK_STEP_TOLERANCE_US: i64 = 250_000;
const MAX_SAMPLE_ELAPSED_US: i64 = 7_500_000;

pub struct Collector {
    boot_id: String,
    ticks_per_second: i64,
    page_size: i64,
    restricted_proc: bool,
    previous: Option<Baseline>,
}

#[derive(Clone, Copy)]
struct Stamp {
    wall_us: i64,
    monotonic_us: i64,
    boot_us: i64,
}

impl Stamp {
    fn read() -> io::Result<Self> {
        Ok(Self {
            wall_us: Utc::now().timestamp_micros(),
            monotonic_us: clock_us(libc::CLOCK_MONOTONIC)?,
            boot_us: clock_us(libc::CLOCK_BOOTTIME)?,
        })
    }

    fn discontinuity(self, previous: Self) -> Option<&'static str> {
        let awake = self.monotonic_us - previous.monotonic_us;
        let sleep = self.boot_us - previous.boot_us - awake;
        let wall_elapsed = self.wall_us - previous.wall_us;
        if sleep > SUSPEND_TOLERANCE_US {
            Some("system suspended")
        } else if wall_elapsed <= 0 || (wall_elapsed - awake).abs() > CLOCK_STEP_TOLERANCE_US {
            Some("wall clock changed")
        } else if awake <= 0 {
            Some("monotonic clock advanced by no measurable time")
        } else if awake > MAX_SAMPLE_ELAPSED_US {
            Some("sampling deadline missed")
        } else {
            None
        }
    }

    fn boot_ticks(self, ticks_per_second: i64) -> i64 {
        ((i128::from(self.boot_us) * i128::from(ticks_per_second)) / i128::from(MICROS_PER_SECOND))
            as i64
    }
}

struct Baseline {
    stamp: Stamp,
    cpu: CpuCounters,
    interfaces: HashMap<String, NetCounters>,
    processes: HashMap<i64, ProcessCounters>,
    disk: Option<HashMap<String, DiskCounters>>,
    memory_psi: Option<PressureCounters>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskCounters {
    read_sectors: u64,
    write_sectors: u64,
}

#[derive(Clone, Copy, Debug)]
struct PressureCounters {
    some_us: u64,
    full_us: u64,
}

struct CpuCounters([u64; 8]);

#[derive(Clone, Copy, Debug)]
struct ProcessCounters {
    start_ticks: i64,
    ticks: u64,
}

struct ProcessScan {
    pid: i64,
    name: String,
    exe: Option<String>,
    exe_id: Option<(u64, u64)>,
    counters: ProcessCounters,
    rss: i64,
}

#[derive(Debug)]
struct NetCounters {
    rx: u64,
    tx: u64,
}

impl Collector {
    pub fn new() -> io::Result<Self> {
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        if boot_id.is_empty() {
            return Err(invalid("empty /proc/sys/kernel/random/boot_id"));
        }

        Ok(Self {
            boot_id,
            ticks_per_second: sysconf(libc::_SC_CLK_TCK)?,
            page_size: sysconf(libc::_SC_PAGESIZE)?,
            restricted_proc: fs::read_to_string("/proc/self/mountinfo")
                .is_ok_and(|text| restricted_proc(&text)),
            previous: None,
        })
    }

    pub fn reset(&mut self) {
        self.previous = None;
    }

    pub fn read(&mut self) -> io::Result<Reading> {
        let stamp = Stamp::read()?;
        let cpu = CpuCounters::parse(&fs::read_to_string("/proc/stat")?)?;
        let (ram_used, ram_total) = memory(&fs::read_to_string("/proc/meminfo")?)?;
        let mut partial = self.restricted_proc;
        let interfaces = match fs::read_to_string("/proc/net/dev") {
            Ok(text) => net_counters(&text, &mut partial),
            Err(_) => {
                partial = true;
                HashMap::new()
            }
        };
        let processes = read_processes(self.page_size, &mut partial);
        let disk = read_disk_counters();
        let memory_psi = read_memory_psi();
        let scan_us = clock_us(libc::CLOCK_MONOTONIC)? - stamp.monotonic_us;

        let baseline = Baseline {
            stamp,
            cpu,
            interfaces,
            processes: processes
                .iter()
                .map(|process| (process.pid, process.counters))
                .collect(),
            disk,
            memory_psi,
        };
        let reading = if let Some(previous) = self.previous.as_ref() {
            let interval = stamp
                .discontinuity(previous.stamp)
                .map_or_else(|| baseline.cpu.delta(&previous.cpu), Err);
            match interval {
                Ok((total_ticks, busy_ticks)) => {
                    let start_ticks = previous.stamp.boot_ticks(self.ticks_per_second);
                    let end_ticks = stamp.boot_ticks(self.ticks_per_second);
                    let processes = processes
                        .into_iter()
                        .map(|process| {
                            let cpu_ticks = process.counters.delta(
                                previous.processes.get(&process.pid),
                                start_ticks,
                                end_ticks,
                            );
                            partial |= cpu_ticks.is_none();
                            Process {
                                pid: process.pid,
                                start_ticks: process.counters.start_ticks,
                                name: process.name,
                                exe: process.exe,
                                exe_id: process.exe_id,
                                cpu_ticks,
                                rss: process.rss,
                            }
                        })
                        .collect();
                    partial |= previous
                        .interfaces
                        .keys()
                        .any(|name| !baseline.interfaces.contains_key(name));
                    let interfaces = baseline
                        .interfaces
                        .iter()
                        .map(|(name, counters)| {
                            let (rx, tx) =
                                previous.interfaces.get(name).map_or((None, None), |old| {
                                    (
                                        counter_delta(counters.rx, old.rx),
                                        counter_delta(counters.tx, old.tx),
                                    )
                                });
                            partial |= rx.is_none() || tx.is_none();
                            Interface {
                                name: name.clone(),
                                rx,
                                tx,
                            }
                        })
                        .collect();
                    let metrics = Metrics {
                        disk_read_bytes: disk_delta(
                            baseline.disk.as_ref(),
                            previous.disk.as_ref(),
                            true,
                        ),
                        disk_write_bytes: disk_delta(
                            baseline.disk.as_ref(),
                            previous.disk.as_ref(),
                            false,
                        ),
                        memory_some_us: pressure_delta(
                            baseline.memory_psi,
                            previous.memory_psi,
                            true,
                        ),
                        memory_full_us: pressure_delta(
                            baseline.memory_psi,
                            previous.memory_psi,
                            false,
                        ),
                    };
                    Reading::Sample(Sample {
                        start_us: previous.stamp.wall_us,
                        end_us: stamp.wall_us,
                        elapsed_us: stamp.monotonic_us - previous.stamp.monotonic_us,
                        boot_id: self.boot_id.clone(),
                        total_ticks,
                        busy_ticks,
                        ram_used,
                        ram_total,
                        metrics,
                        processes,
                        interfaces,
                        partial,
                        scan_us,
                    })
                }
                Err(reason) => Reading::Gap {
                    start_us: previous.stamp.wall_us.min(stamp.wall_us),
                    end_us: previous.stamp.wall_us.max(stamp.wall_us),
                    reason: reason.to_owned(),
                },
            }
        } else {
            Reading::Baseline {
                at_us: stamp.wall_us,
            }
        };
        self.previous = Some(baseline);
        Ok(reading)
    }
}

impl CpuCounters {
    fn parse(text: &str) -> io::Result<Self> {
        let mut fields = text
            .lines()
            .next()
            .unwrap_or_default()
            .split_ascii_whitespace();
        if fields.next() != Some("cpu") {
            return Err(invalid("aggregate CPU counters missing from /proc/stat"));
        }
        let mut values = [0; 8];
        // Guest time is already included in the user and nice counters.
        for value in &mut values {
            *value = fields
                .next()
                .and_then(|field| field.parse().ok())
                .ok_or_else(|| invalid("invalid aggregate CPU counter in /proc/stat"))?;
        }
        Ok(Self(values))
    }

    fn delta(&self, old: &Self) -> Result<(i64, i64), &'static str> {
        let mut total = 0_i64;
        let mut idle = 0_i64;
        for (index, (&new, &old)) in self.0.iter().zip(&old.0).enumerate() {
            let delta = counter_delta(new, old).ok_or("system CPU counter reset")?;
            total = total
                .checked_add(delta)
                .ok_or("system CPU counter overflow")?;
            if index == 3 || index == 4 {
                idle += delta;
            }
        }
        if total == 0 {
            return Err("system CPU counters did not advance");
        }
        Ok((total, total - idle))
    }
}

impl ProcessCounters {
    fn delta(&self, old: Option<&Self>, interval_start: i64, interval_end: i64) -> Option<i64> {
        if let Some(old) = old.filter(|old| old.start_ticks == self.start_ticks) {
            return counter_delta(self.ticks, old.ticks);
        }
        // A start time in the same clock tick as the endpoint is ambiguous.
        if self.start_ticks > interval_start && self.start_ticks < interval_end {
            i64::try_from(self.ticks).ok()
        } else {
            None
        }
    }
}

fn clock_us(clock: libc::clockid_t) -> io::Result<i64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // clock_gettime writes one timespec to the provided pointer.
    if unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let micros =
        i128::from(time.tv_sec) * i128::from(MICROS_PER_SECOND) + i128::from(time.tv_nsec) / 1_000;
    i64::try_from(micros).map_err(|_| invalid("clock timestamp overflow"))
}

fn sysconf(value: libc::c_int) -> io::Result<i64> {
    // sysconf accepts these constants without dereferencing memory.
    let result = unsafe { libc::sysconf(value) };
    if result <= 0 {
        return Err(invalid(
            "could not read Linux page size or clock tick frequency",
        ));
    }
    i64::try_from(i128::from(result)).map_err(|_| invalid("sysconf value overflow"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn counter_delta(new: u64, old: u64) -> Option<i64> {
    i64::try_from(new.checked_sub(old)?).ok()
}

fn read_disk_counters() -> Option<HashMap<String, DiskCounters>> {
    let text = fs::read_to_string("/proc/diskstats").ok()?;
    let mut devices = HashMap::new();
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let major = fields.next()?.parse::<u32>().ok()?;
        let minor = fields.next()?.parse::<u32>().ok()?;
        let name = fields.next()?;
        let values: Vec<u64> = fields.map(str::parse).collect::<Result<_, _>>().ok()?;
        if values.len() < 7 {
            return None;
        }
        let sysfs = format!("/sys/dev/block/{major}:{minor}");
        let path = fs::canonicalize(&sysfs).ok()?;
        // Whole hardware-backed devices only: partitions and virtual stacks (loop,
        // device mapper, md, ram disks, etc.) are omitted to avoid double counting.
        if path.join("partition").exists()
            || !path.join("device").exists()
            || path.to_string_lossy().contains("/virtual/")
        {
            continue;
        }
        devices.insert(
            name.to_owned(),
            DiskCounters {
                read_sectors: values[2],
                write_sectors: values[6],
            },
        );
    }
    (!devices.is_empty()).then_some(devices)
}

fn disk_delta(
    new: Option<&HashMap<String, DiskCounters>>,
    old: Option<&HashMap<String, DiskCounters>>,
    read: bool,
) -> Option<i64> {
    let (new, old) = (new?, old?);
    if new.len() != old.len() || new.keys().any(|name| !old.contains_key(name)) {
        return None;
    }
    let sectors = new.iter().try_fold(0_u64, |sum, (name, counters)| {
        let previous = old.get(name)?;
        let (now, before) = if read {
            (counters.read_sectors, previous.read_sectors)
        } else {
            (counters.write_sectors, previous.write_sectors)
        };
        sum.checked_add(now.checked_sub(before)?)
    })?;
    i64::try_from(sectors.checked_mul(512)?).ok()
}

fn read_memory_psi() -> Option<PressureCounters> {
    parse_memory_psi(&fs::read_to_string("/proc/pressure/memory").ok()?)
}

fn parse_memory_psi(text: &str) -> Option<PressureCounters> {
    fn total(line: &str) -> Option<u64> {
        line.split_ascii_whitespace()
            .find_map(|field| field.strip_prefix("total=")?.parse().ok())
    }
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        match fields.next()? {
            "some" => some = total(line),
            "full" => full = total(line),
            _ => return None,
        }
    }
    Some(PressureCounters {
        some_us: some?,
        full_us: full?,
    })
}

fn pressure_delta(
    new: Option<PressureCounters>,
    old: Option<PressureCounters>,
    some: bool,
) -> Option<i64> {
    let (new, old) = (new?, old?);
    counter_delta(
        if some { new.some_us } else { new.full_us },
        if some { old.some_us } else { old.full_us },
    )
}

fn memory(text: &str) -> io::Result<(i64, i64)> {
    let kb = |label| {
        let mut fields = text
            .lines()
            .find_map(|line| line.strip_prefix(label))?
            .split_ascii_whitespace();
        let value: i64 = fields.next()?.parse().ok()?;
        (fields.next()? == "kB" && value >= 0)
            .then(|| value.checked_mul(1024))
            .flatten()
    };
    let total = kb("MemTotal:").ok_or_else(|| invalid("invalid MemTotal in /proc/meminfo"))?;
    let available = kb("MemAvailable:")
        .filter(|&available| available <= total)
        .ok_or_else(|| invalid("invalid MemAvailable in /proc/meminfo"))?;
    Ok((total - available, total))
}

fn net_counters(text: &str, partial: &mut bool) -> HashMap<String, NetCounters> {
    let mut interfaces = HashMap::new();
    let mut lines = text.lines();
    if !lines.next().is_some_and(|line| line.starts_with("Inter-"))
        || !lines
            .next()
            .is_some_and(|line| line.trim_start().starts_with("face"))
    {
        *partial = true;
        return interfaces;
    }
    for line in lines {
        let entry = line.rsplit_once(':').and_then(|(name, fields)| {
            let mut fields = fields.split_ascii_whitespace();
            let rx = fields.next()?.parse().ok()?;
            let tx = fields.nth(7)?.parse().ok()?;
            Some((name.trim(), NetCounters { rx, tx }))
        });
        if let Some((name, counters)) = entry.filter(|(name, _)| !name.is_empty()) {
            interfaces.insert(name.to_owned(), counters);
        } else {
            *partial = true;
        }
    }
    interfaces
}

fn restricted_proc(mountinfo: &str) -> bool {
    mountinfo.lines().any(|line| {
        let Some((mount, filesystem)) = line.split_once(" - ") else {
            return false;
        };
        if mount.split_ascii_whitespace().nth(4) != Some("/proc") {
            return false;
        }
        let mut fields = filesystem.split_ascii_whitespace();
        fields.next() == Some("proc")
            && fields.nth(1).is_some_and(|options| {
                options.split(',').any(|option| {
                    option
                        .strip_prefix("hidepid=")
                        .is_some_and(|value| value != "0" && value != "off")
                })
            })
    })
}

fn read_processes(page_size: i64, partial: &mut bool) -> Vec<ProcessScan> {
    let mut processes = Vec::new();
    let entries = match fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(_) => {
            *partial = true;
            return processes;
        }
    };
    let mut stat = Vec::with_capacity(512);
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                *partial |= !exited(&error);
                continue;
            }
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        match read_process(&entry.path(), pid, page_size, &mut stat, partial) {
            Ok(process) => processes.push(process),
            Err(error) => *partial |= !exited(&error),
        }
    }
    processes
}

fn read_process(
    path: &Path,
    pid: i64,
    page_size: i64,
    stat: &mut Vec<u8>,
    partial: &mut bool,
) -> io::Result<ProcessScan> {
    // A directory descriptor keeps stat and exe tied to the same PID instance.
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(path)?;
    stat.clear();
    open_proc_file(&directory, c"stat", libc::O_RDONLY)?.read_to_end(stat)?;
    let text = String::from_utf8_lossy(stat);
    let (name, counters, rss) =
        parse_process(&text, page_size).ok_or_else(|| invalid("invalid /proc/PID/stat"))?;

    let (exe, exe_id) = match read_executable(&directory) {
        Ok((path, identity)) => (Some(path), Some(identity)),
        Err(error) => {
            // Kernel threads, zombies and processes that just exited may have no executable.
            *partial |= !exited(&error);
            (None, None)
        }
    };
    Ok(ProcessScan {
        pid,
        name: name.to_owned(),
        exe,
        exe_id,
        counters,
        rss,
    })
}

fn open_proc_file(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // The directory descriptor is live and the name is NUL terminated.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // openat returned an owned, open file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_executable(directory: &File) -> io::Result<(String, (u64, u64))> {
    // Derive both values from one open executable, even if the process execs again.
    let exe = open_proc_file(directory, c"exe", libc::O_PATH)?;
    let metadata = exe.metadata()?;
    let path = fs::read_link(format!("/proc/self/fd/{}", exe.as_raw_fd()))?;
    Ok((
        path.to_string_lossy().into_owned(),
        (metadata.dev(), metadata.ino()),
    ))
}

fn exited(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

fn parse_process(text: &str, page_size: i64) -> Option<(&str, ProcessCounters, i64)> {
    let (_, name_and_fields) = text.split_once(" (")?;
    let (name, fields) = name_and_fields.rsplit_once(") ")?;
    let mut fields = fields.split_ascii_whitespace();
    // The state is field 3. Use only this thread group's own user and system time.
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system = fields.next()?.parse().ok()?;
    let start_ticks = fields.nth(6)?.parse().ok()?;
    let pages: i64 = fields.nth(1)?.parse().ok()?;
    let rss = pages.max(0).checked_mul(page_size)?;
    Some((
        name,
        ProcessCounters {
            start_ticks,
            ticks: user.checked_add(system)?,
        },
        rss,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_cpu_excludes_duplicate_guest_ticks_and_wait_time() {
        let old = CpuCounters::parse("cpu 100 50 100 200 20 10 10 5 30 10\ncpu0").unwrap();
        let new = CpuCounters::parse("cpu 140 50 120 220 30 15 15 5 60 10\ncpu0").unwrap();
        assert_eq!(new.delta(&old), Ok((100, 70)));
        assert_eq!(old.delta(&new), Err("system CPU counter reset"));
        assert_eq!(new.delta(&new), Err("system CPU counters did not advance"));
        assert!(CpuCounters::parse("cpu 140 50 120 220").is_err());
    }

    #[test]
    fn memory_and_process_rss_use_bytes() {
        assert_eq!(
            memory("MemTotal: 16000 kB\nMemFree: 2000 kB\nMemAvailable: 6000 kB\n").unwrap(),
            (10_240_000, 16_384_000)
        );
        assert!(memory("MemTotal: 16000 kB\nMemFree: 2000 kB\n").is_err());

        let text = "22 (with )\n spaces) S 1 1 1 0 -1 4194304 10 0 0 0 21 8 40 9 20 0 2 0 1500 108061 18 0\n";
        let (name, counters, rss) = parse_process(text, 4096).unwrap();
        assert_eq!(name, "with )\n spaces");
        assert_eq!(counters.ticks, 29);
        assert_eq!(counters.start_ticks, 1500);
        assert_eq!(rss, 73_728);
        assert!(parse_process("1 (truncated) S 1", 4096).is_none());
    }

    #[test]
    fn disk_throughput_uses_whole_device_sector_deltas() {
        let old = HashMap::from([
            (
                "sda".to_owned(),
                DiskCounters {
                    read_sectors: 10,
                    write_sectors: 20,
                },
            ),
            (
                "nvme0n1".to_owned(),
                DiskCounters {
                    read_sectors: 100,
                    write_sectors: 200,
                },
            ),
        ]);
        let new = HashMap::from([
            (
                "sda".to_owned(),
                DiskCounters {
                    read_sectors: 15,
                    write_sectors: 27,
                },
            ),
            (
                "nvme0n1".to_owned(),
                DiskCounters {
                    read_sectors: 101,
                    write_sectors: 203,
                },
            ),
        ]);
        assert_eq!(disk_delta(Some(&new), Some(&old), true), Some(6 * 512));
        assert_eq!(disk_delta(Some(&new), Some(&old), false), Some(10 * 512));
        assert_eq!(disk_delta(None, Some(&old), true), None);
        let reset = HashMap::from([(
            "sda".to_owned(),
            DiskCounters {
                read_sectors: 1,
                write_sectors: 1,
            },
        )]);
        assert_eq!(disk_delta(Some(&reset), Some(&old), true), None);
    }

    #[test]
    fn memory_psi_reports_cumulative_microsecond_deltas() {
        let old = parse_memory_psi("some avg10=0.00 avg60=0.00 avg300=0.00 total=120\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=50\n").unwrap();
        let new = parse_memory_psi("some avg10=0.01 avg60=0.00 avg300=0.00 total=172\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=55\n").unwrap();
        assert_eq!(pressure_delta(Some(new), Some(old), true), Some(52));
        assert_eq!(pressure_delta(Some(new), Some(old), false), Some(5));
        assert_eq!(pressure_delta(Some(old), Some(new), true), None);
        assert!(parse_memory_psi("some avg10=0 total=1\n").is_none());
    }

    #[test]
    fn executable_identity_matches_the_running_file() {
        let directory = File::open("/proc/self").unwrap();
        let (label, identity) = read_executable(&directory).unwrap();
        assert!(!label.is_empty());
        let metadata = fs::metadata("/proc/self/exe").unwrap();
        assert_eq!(identity, (metadata.dev(), metadata.ino()));
    }

    #[test]
    fn pid_reuse_consumes_only_the_new_process_ticks() {
        let old = ProcessCounters {
            start_ticks: 50,
            ticks: 400,
        };
        let running = ProcessCounters {
            start_ticks: 50,
            ticks: 450,
        };
        let replacement = ProcessCounters {
            start_ticks: 150,
            ticks: 3,
        };
        assert_eq!(running.delta(Some(&old), 100, 200), Some(50));
        assert_eq!(replacement.delta(Some(&old), 100, 200), Some(3));
        assert_eq!(old.delta(Some(&running), 100, 200), None);
        for start_ticks in [50, 100, 200, 250] {
            let process = ProcessCounters {
                start_ticks,
                ticks: 3,
            };
            assert_eq!(process.delta(None, 100, 200), None);
        }
    }

    #[test]
    fn network_keeps_interfaces_and_handles_partial_reads() {
        let header = "Inter-| Receive | Transmit\n face | bytes | bytes\n";
        let mut partial = false;
        let old = net_counters(
            &format!("{header}eth0: 100 1 0 0 0 0 0 0 500 3 0 0 0 0 0 0\n"),
            &mut partial,
        );
        assert!(!partial);
        let new = net_counters(
            &format!(
                "{header}broken: 1 2\nwg0: 2 0 0 0 0 0 0 0 9 0 0 0 0 0 0 0\neth0: 300 2 0 0 0 0 0 0 5 1 0 0 0 0 0 0\n"
            ),
            &mut partial,
        );
        assert!(partial);
        assert_eq!(new.len(), 2);
        assert_eq!(new["wg0"].tx, 9);
        assert_eq!(counter_delta(new["eth0"].rx, old["eth0"].rx), Some(200));
        assert_eq!(counter_delta(new["eth0"].tx, old["eth0"].tx), None);
    }

    #[test]
    fn detects_sleep_and_wall_clock_steps() {
        let first = Stamp {
            wall_us: 10_000_000,
            monotonic_us: 100_000,
            boot_us: 2_000_000,
        };
        let normal = Stamp {
            wall_us: 15_000_000,
            monotonic_us: 5_100_000,
            boot_us: 7_000_000,
        };
        assert_eq!(normal.discontinuity(first), None);
        let after_suspend = Stamp {
            wall_us: 20_000_000,
            boot_us: 12_000_000,
            ..normal
        };
        assert_eq!(after_suspend.discontinuity(first), Some("system suspended"));
        let after_clock_step = Stamp {
            wall_us: 9_000_000,
            ..normal
        };
        assert_eq!(
            after_clock_step.discontinuity(first),
            Some("wall clock changed")
        );
    }

    #[test]
    fn detects_a_missed_sampling_deadline() {
        let first = Stamp {
            wall_us: 10_000_000,
            monotonic_us: 100_000,
            boot_us: 2_000_000,
        };
        let later = |elapsed| Stamp {
            wall_us: first.wall_us + elapsed,
            monotonic_us: first.monotonic_us + elapsed,
            boot_us: first.boot_us + elapsed,
        };
        assert_eq!(later(7_500_000).discontinuity(first), None);
        assert_eq!(
            later(7_500_001).discontinuity(first),
            Some("sampling deadline missed")
        );
    }

    #[test]
    fn detects_proc_mount_with_hidden_processes() {
        assert!(restricted_proc(
            "29 20 0:26 / /proc rw - proc proc rw,hidepid=invisible"
        ));
        assert!(!restricted_proc(
            "29 20 0:26 / /proc rw - proc proc rw,hidepid=off"
        ));
        assert!(!restricted_proc(
            "29 20 0:26 / /nested/proc rw - proc proc rw,hidepid=2"
        ));
    }
}
