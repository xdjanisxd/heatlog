use crate::Result;
use crate::model::Metrics;
use crate::store::{partitions, reader, utc_day};
use chrono::{DateTime, Local};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;

pub mod apps;
pub mod timeline;

pub struct Point {
    pub start_us: i64,
    pub end_us: i64,
    pub cpu: Option<f64>,
    pub ram: Option<f64>,
    pub cpu_temp_c: Option<f64>,
    pub net_rx_bytes_per_sec: Option<f64>,
    pub net_tx_bytes_per_sec: Option<f64>,
    pub net_interface: Option<String>,
    pub disk_read_bytes_per_sec: Option<f64>,
    pub disk_write_bytes_per_sec: Option<f64>,
}

pub struct Detail {
    pub text: String,
    pub rows: Vec<DetailRow>,
}

#[derive(Clone, Debug)]
pub struct DetailRow {
    /// Machine wide CPU percentage points; `None` means no process counters were available.
    pub cpu_percent_points: Option<f64>,
    pub cpu_partial: bool,
    /// Resident set size in bytes, summed across the displayed group.
    pub ram_bytes: i64,
    /// Existing CLI display label (full executable path where available).
    pub name: String,
    /// Disk rate; `None` means unknown and `Some(0.0)` means measured zero.
    pub disk_read_bytes_per_sec: Option<f64>,
    pub disk_write_bytes_per_sec: Option<f64>,
    pub read_partial: bool,
    pub write_partial: bool,
}

#[derive(Clone, Copy)]
pub enum SortField {
    Cpu,
    Ram,
    DiskRead,
    DiskWrite,
    Name,
}

#[derive(Clone, Copy)]
pub struct SortOrder {
    pub field: SortField,
    pub ascending: bool,
}

#[derive(Clone, Copy)]
pub struct ReportOptions {
    pub by_process: bool,
    pub sort: Option<SortOrder>,
}

fn local(us: i64) -> String {
    DateTime::from_timestamp_micros(us)
        .unwrap()
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

pub fn history(dir: &Path, before_us: i64, limit: usize) -> Result<Vec<Point>> {
    timeline::history_before(dir, before_us, limit)
}

pub fn peaks(dir: &Path, since: i64, limit: usize) -> Result<String> {
    let mut peaks: Vec<(f64, i64, bool)> = Vec::new();
    let limit = i64::try_from(limit)?;
    let first_day = utc_day(since)?;
    for (_, path) in partitions(dir)?
        .into_iter()
        .filter(|(d, _)| *d >= first_day)
    {
        let Some(db) = reader(&path)? else {
            continue;
        };
        let mut stmt = db.prepare(
            "SELECT 100.0*busy_ticks/total_ticks AS pct,end_us,partial FROM frames
            WHERE reason IS NULL AND end_us>=? ORDER BY pct DESC,end_us DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![since, limit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        for p in rows {
            peaks.push(p?);
        }
    }
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    if peaks.is_empty() {
        return Ok("No recorded CPU samples in this period.\n".into());
    }
    let mut text = String::from("Total CPU   Interval end (local time)     Coverage\n");
    for (pct, end, partial) in peaks.into_iter().take(limit as usize) {
        writeln!(
            text,
            "{pct:8.2}%  {}  {}",
            local(end),
            if partial { "partial" } else { "sampled" }
        )?;
    }
    Ok(text)
}

fn label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn rate(bytes: Option<i64>, elapsed: i64) -> String {
    bytes.map_or_else(
        || "unknown".into(),
        |n| human_rate(n as f64 * 1e6 / elapsed as f64),
    )
}

fn human_rate(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() {
        return "unknown".into();
    }
    let units = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let mut value = bytes_per_second;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.1} {}", units[unit])
    } else {
        format!("{value:.2} {}", units[unit])
    }
}

#[derive(Default)]
struct Usage {
    display: String,
    sort_name: String,
    ticks: i64,
    rss: i64,
    unknown: usize,
    known: usize,
    read: i64,
    read_known: usize,
    read_unknown: usize,
    write: i64,
    write_known: usize,
    write_unknown: usize,
}

pub(super) fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for name in rows {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn process_report(
    db: &Connection,
    frame: i64,
    epoch: i64,
    elapsed: i64,
    total: i64,
    busy: i64,
    options: ReportOptions,
    text: &mut String,
) -> Result<Vec<DetailRow>> {
    // One indexed lookup per process identity in this UTC day restores its most
    // recent state. A NULL RSS marks departure; a NULL CPU marks an unknown delta.
    let has_proc_disk = has_column(db, "changes", "disk_read_bytes")?
        && has_column(db, "changes", "disk_write_bytes")?;
    let read_expr = if has_proc_disk {
        "c.disk_read_bytes"
    } else {
        "NULL"
    };
    let write_expr = if has_proc_disk {
        "c.disk_write_bytes"
    } else {
        "NULL"
    };
    let mut stmt = db.prepare(&format!(
        "SELECT p.pid,p.name,p.exe,c.cpu,c.rss,p.file_id,{read_expr},{write_expr} FROM processes p CROSS JOIN changes c
        ON c.epoch=?1 AND c.proc=p.id AND c.frame=(SELECT frame FROM changes
        WHERE epoch=?1 AND proc=p.id AND frame<=?2 ORDER BY frame DESC LIMIT 1)
        WHERE c.rss IS NOT NULL"
    ))?;
    let mut rows = stmt.query(params![epoch, frame])?;
    let mut groups = HashMap::<(bool, String), Usage>::new();
    while let Some(r) = rows.next()? {
        let pid: i64 = r.get(0)?;
        let name: String = r.get(1)?;
        let exe: String = r.get(2)?;
        let file_id: String = r.get(5)?;
        let fallback = file_id.is_empty();
        let app = if fallback {
            format!("{} [name only]", label(&name))
        } else {
            label(&exe)
        };
        let sort_name = match options.sort {
            Some(SortOrder {
                field: SortField::Name,
                ..
            }) if options.by_process || fallback => name.to_lowercase(),
            Some(SortOrder {
                field: SortField::Name,
                ..
            }) => exe.rsplit('/').next().unwrap_or(&exe).to_lowercase(),
            _ => String::new(),
        };
        let (key, display) = if options.by_process {
            (
                pid.to_string(),
                format!("PID {pid}  {}  {app}", label(&name)),
            )
        } else if fallback {
            (name, app)
        } else {
            (file_id, app)
        };
        let usage = groups.entry((fallback, key)).or_default();
        // One stable path labels aliases of the same executable inode.
        if usage.display.is_empty() || display < usage.display {
            usage.display = display;
            usage.sort_name = sort_name;
        }
        if let Some(ticks) = r.get::<_, Option<i64>>(3)? {
            usage.ticks += ticks;
            usage.known += 1;
        } else {
            usage.unknown += 1;
        }
        usage.rss += r.get::<_, i64>(4)?;
        if let Some(n) = r.get::<_, Option<i64>>(6)? {
            usage.read += n;
            usage.read_known += 1;
        } else {
            usage.read_unknown += 1;
        }
        if let Some(n) = r.get::<_, Option<i64>>(7)? {
            usage.write += n;
            usage.write_known += 1;
        } else {
            usage.write_unknown += 1;
        }
    }
    let accounted: i64 = groups.values().map(|u| u.ticks).sum();
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|(left_key, left), (right_key, right)| {
        let default_order = || {
            right
                .ticks
                .cmp(&left.ticks)
                .then(right.rss.cmp(&left.rss))
                .then(left.display.cmp(&right.display))
                .then(left_key.cmp(right_key))
        };
        let Some(sort) = options.sort else {
            return default_order();
        };
        let (first, second) = if sort.ascending {
            (left, right)
        } else {
            (right, left)
        };
        let primary = match sort.field {
            SortField::Cpu => (left.known == 0)
                .cmp(&(right.known == 0))
                .then(first.ticks.cmp(&second.ticks)),
            SortField::Ram => first.rss.cmp(&second.rss),
            SortField::DiskRead => (left.read_known == 0)
                .cmp(&(right.read_known == 0))
                .then(first.read.cmp(&second.read)),
            SortField::DiskWrite => (left.write_known == 0)
                .cmp(&(right.write_known == 0))
                .then(first.write.cmp(&second.write)),
            SortField::Name => first.sort_name.cmp(&second.sort_name),
        };
        primary.then_with(default_order)
    });
    writeln!(
        text,
        "{}  (CPU in machine-wide percentage points, RSS at interval end)",
        if options.by_process {
            "Processes"
        } else {
            "Applications"
        }
    )?;
    let mut detail_rows = Vec::with_capacity(groups.len());
    for (_, u) in groups {
        let key = u.display;
        let cpu_points = if u.known == 0 {
            None
        } else {
            Some(100.0 * u.ticks as f64 / total as f64)
        };
        let cpu = if let Some(value) = cpu_points {
            format!("{value:.2} pp")
        } else {
            "unknown".into()
        };
        let note = if u.unknown != 0 && u.known != 0 {
            " [partial CPU]"
        } else {
            ""
        };
        writeln!(
            text,
            "  {cpu:>9}  {:9.2} MiB  Read {}  Write {}  {key}{note}",
            u.rss as f64 / 1048576.,
            aggregate_rate(u.read, u.read_known, u.read_unknown, elapsed),
            aggregate_rate(u.write, u.write_known, u.write_unknown, elapsed),
        )?;
        detail_rows.push(DetailRow {
            cpu_percent_points: cpu_points,
            cpu_partial: u.unknown > 0 && u.known > 0,
            ram_bytes: u.rss,
            name: key,
            disk_read_bytes_per_sec: aggregate_rate_value(u.read, u.read_known, elapsed),
            disk_write_bytes_per_sec: aggregate_rate_value(u.write, u.write_known, elapsed),
            read_partial: u.read_known > 0 && u.read_unknown > 0,
            write_partial: u.write_known > 0 && u.write_unknown > 0,
        });
    }
    writeln!(
        text,
        "Unattributed CPU: {:.2} pp (includes interrupts, exited processes and scan timing).",
        100.0 * (busy - accounted) as f64 / total as f64
    )?;
    writeln!(
        text,
        "Summed RSS can count shared pages more than once. Processes that start and exit between scans cannot be identified."
    )?;
    Ok(detail_rows)
}

fn aggregate_rate(bytes: i64, known: usize, unknown: usize, elapsed: i64) -> String {
    if known == 0 {
        return "unknown".into();
    }
    let value = human_rate(bytes as f64 * 1e6 / elapsed as f64);
    if unknown > 0 {
        format!("{value} partial")
    } else {
        value
    }
}

fn aggregate_rate_value(bytes: i64, known: usize, elapsed: i64) -> Option<f64> {
    (known > 0).then_some(bytes as f64 * 1e6 / elapsed as f64)
}

struct Frame {
    id: i64,
    start: i64,
    end: i64,
    reason: Option<String>,
}

pub fn detail(dir: &Path, at_us: i64, by_process: bool) -> Result<Detail> {
    detail_with_options(
        dir,
        at_us,
        ReportOptions {
            by_process,
            sort: None,
        },
    )
}

pub fn detail_with_options(dir: &Path, at_us: i64, options: ReportOptions) -> Result<Detail> {
    let day = utc_day(at_us)?;
    // A record belongs to its end day. Later partitions can contain an
    // interval or a restart gap spanning the requested instant.
    for (_, path) in partitions(dir)?.into_iter().filter(|(d, _)| *d >= day) {
        let Some(db) = reader(&path)? else {
            continue;
        };
        let frame = db
            .query_row(
                "SELECT id,start_us,end_us,reason FROM frames WHERE end_us>=?1 AND
            (start_us<?1 OR start_us=end_us AND start_us=?1) ORDER BY end_us,id DESC LIMIT 1",
                [at_us],
                |r| {
                    Ok(Frame {
                        id: r.get(0)?,
                        start: r.get(1)?,
                        end: r.get(2)?,
                        reason: r.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(f) = frame else {
            continue;
        };
        if let Some(reason) = f.reason {
            return Ok(Detail {
                text: format!(
                    "Recording gap: {} to {} ({reason}).\n",
                    local(f.start),
                    local(f.end)
                ),
                rows: Vec::new(),
            });
        }
        let (epoch,elapsed,total,busy,ram,ram_total,partial):(i64,i64,i64,i64,i64,i64,bool)=db.query_row(
            "SELECT epoch,elapsed_us,total_ticks,busy_ticks,ram_used,ram_total,partial FROM frames WHERE id=?",[f.id],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))?;
        let mut text = format!(
            "Interval ({}, {}] local\nCPU {:.2}% (interval average)  RAM {:.2} / {:.2} MiB  Coverage: {}\n",
            local(f.start),
            local(f.end),
            100.0 * busy as f64 / total as f64,
            ram as f64 / 1048576.,
            ram_total as f64 / 1048576.,
            if partial {
                "partial (some counters or identities unavailable)"
            } else {
                "sampled"
            }
        );
        // Older day files predate frame_metrics. Keep their detail output byte
        // for byte compatible by omitting this section when the table is absent.
        let has_metrics: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='frame_metrics')",
            [], |r| r.get(0),
        )?;
        if has_metrics {
            let has_temp = has_column(&db, "frame_metrics", "cpu_temp_milli_c")?;
            let temp_expr = if has_temp { "cpu_temp_milli_c" } else { "NULL" };
            let metrics = db
                .query_row(
                    &format!("SELECT disk_read_bytes,disk_write_bytes,memory_some_us,memory_full_us,{temp_expr} FROM frame_metrics WHERE frame=?"),
                    [f.id],
                    |row| Ok(Metrics {
                        disk_read_bytes: row.get(0)?,
                        disk_write_bytes: row.get(1)?,
                        memory_some_us: row.get(2)?,
                        memory_full_us: row.get(3)?,
                        cpu_temp_milli_c: row.get(4)?,
                    }),
                )
                .optional()?.unwrap_or_default();
            writeln!(
                text,
                "Disk   Read {}  Write {}",
                rate(metrics.disk_read_bytes, elapsed),
                rate(metrics.disk_write_bytes, elapsed)
            )?;
            writeln!(
                text,
                "Memory PSI   Some {}  Full {}",
                percent(metrics.memory_some_us, elapsed),
                percent(metrics.memory_full_us, elapsed)
            )?;
            writeln!(
                text,
                "CPU temperature   {}",
                metrics.cpu_temp_milli_c.map_or_else(
                    || "unknown".into(),
                    |v| format!("{:.1} °C", v as f64 / 1000.)
                )
            )?;
        }
        text.push_str("Interfaces\n");
        let mut net = db.prepare("SELECT name,rx,tx FROM interfaces WHERE frame=?")?;
        let mut rows = net.query([f.id])?;
        let mut interfaces = Vec::new();
        while let Some(r) = rows.next()? {
            interfaces.push((
                label(r.get_ref(0)?.as_str()?),
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ));
        }
        interfaces.sort_by(|a, b| {
            let activity = |x: &(String, Option<i64>, Option<i64>)| {
                x.1.unwrap_or(0).saturating_add(x.2.unwrap_or(0))
            };
            let known = |x: &(String, Option<i64>, Option<i64>)| x.1.is_some() || x.2.is_some();
            known(b)
                .cmp(&known(a))
                .then(activity(b).cmp(&activity(a)))
                .then(a.0.cmp(&b.0))
        });
        for (name, rx, tx) in interfaces {
            writeln!(
                text,
                "  {}  RX {}  TX {}",
                name,
                rate(rx, elapsed),
                rate(tx, elapsed)
            )?;
        }
        let rows = process_report(&db, f.id, epoch, elapsed, total, busy, options, &mut text)?;
        return Ok(Detail { text, rows });
    }
    Ok(Detail {
        text: format!(
            "Recording gap: no interval covers {} local.\n",
            local(at_us)
        ),
        rows: Vec::new(),
    })
}

fn percent(stall_us: Option<i64>, elapsed_us: i64) -> String {
    stall_us.map_or_else(
        || "unknown".into(),
        |us| format!("{:.2}%", 100.0 * us as f64 / elapsed_us as f64),
    )
}
