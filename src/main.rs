mod collector;
mod model;
mod query;
mod store;
mod tui;

use chrono::{Local, NaiveDateTime, TimeZone, Utc};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const USAGE: &str = "heatlog collect\nheatlog peaks [--since yesterday|today|YYYY-MM-DD|DATETIME] [--limit N]\nheatlog at \"YYYY-MM-DD HH:MM:SS[.ffffff]\" [--by app|process]\nheatlog tui\n\nTimes use the local timezone. Explicit RFC 3339 offsets are also accepted.\nHistory directory: /var/lib/heatlog (override with HEATLOG_DATA_DIR).";
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn collect(dir: &Path) -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // The handler only sets a lock-free atomic flag.
        if unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) } == libc::SIG_ERR
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let mut collector = collector::Collector::new()?;
    let mut writer = store::Writer::new(dir, Utc::now().timestamp_micros())?;
    let mut next = Instant::now();
    let mut last_log: Option<Instant> = None;
    let mut recovery = "collector start or restart";
    while !STOP.load(Ordering::Relaxed) {
        let result = match collector.read() {
            Ok(reading) => writer
                .record(&reading, recovery)
                .inspect_err(|_| recovery = "storage write failure"),
            Err(e) => {
                collector.reset();
                recovery = "procfs read failure";
                Err(e.into())
            }
        };
        if let Err(error) = result {
            if last_log.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                eprintln!("heatlog: sample unavailable: {error}");
                last_log = Some(Instant::now());
            }
        } else {
            recovery = "missing samples";
        }
        next += Duration::from_secs(5);
        if next <= Instant::now() {
            next = Instant::now() + Duration::from_secs(5);
        }
        // sleep(2) via poll returns immediately when the stop signal arrives.
        while !STOP.load(Ordering::Relaxed) {
            let remaining = next.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            unsafe {
                libc::poll(std::ptr::null_mut(), 0, remaining.as_millis().max(1) as i32);
            }
        }
    }
    Ok(())
}

fn local_time(text: &str) -> Result<i64> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(t.timestamp_micros());
    }
    let local = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")?;
    Local
        .from_local_datetime(&local)
        .single()
        .map(|t| t.timestamp_micros())
        .ok_or_else(|| {
            "ambiguous or nonexistent local time; supply an RFC 3339 time with an offset".into()
        })
}

fn since(text: &str) -> Result<i64> {
    let today = Local::now().date_naive();
    let day = match text {
        "today" => today,
        "yesterday" => today.pred_opt().ok_or("date out of range")?,
        s if s.len() == 10 => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")?,
        s => return local_time(s),
    };
    local_time(&format!("{day} 00:00:00"))
}

fn run() -> Result<()> {
    let dir = std::env::var_os("HEATLOG_DATA_DIR")
        .map_or_else(|| PathBuf::from("/var/lib/heatlog"), PathBuf::from);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["--help"] | ["-h"] | ["help"] => println!("{USAGE}"),
        ["collect"] => return collect(&dir),
        ["tui"] => return tui::run(&dir),
        ["at", time] | ["at", time, "--by", "app"] => {
            print!("{}", query::detail(&dir, local_time(time)?, false)?.text)
        }
        ["at", time, "--by", "process"] => {
            print!("{}", query::detail(&dir, local_time(time)?, true)?.text)
        }
        ["peaks", opts @ ..] => {
            let mut start = "yesterday";
            let mut limit = 10;
            let mut opts = opts.iter();
            while let Some(opt) = opts.next() {
                let value = opts.next().ok_or("missing option value")?;
                match *opt {
                    "--since" => start = value,
                    "--limit" => limit = value.parse()?,
                    _ => return Err(format!("unknown peaks option {opt}").into()),
                }
            }
            if limit == 0 {
                return Err("--limit must be positive".into());
            }
            print!("{}", query::peaks(&dir, since(start)?, limit)?);
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("heatlog: {e}");
        std::process::exit(1);
    }
}
