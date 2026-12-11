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
}

pub struct Detail {
    pub text: String,
}

#[derive(Clone, Copy)]
pub enum SortField {
    Cpu,
    Ram,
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
    let mut points = Vec::new();
    for (_, path) in partitions(dir)?.into_iter().rev() {
        if points.len() == limit {
            break;
        }
        let Some(db) = reader(&path)? else {
            continue;
        };
        let mut stmt=db.prepare("SELECT start_us,end_us,100.0*busy_ticks/total_ticks,100.0*ram_used/ram_total FROM frames WHERE end_us<=? ORDER BY end_us DESC,id DESC LIMIT ?")?;
        let rows = stmt.query_map(params![before_us, (limit - points.len()) as i64], |r| {
            Ok(Point {
                start_us: r.get(0)?,
                end_us: r.get(1)?,
                cpu: r.get(2)?,
                ram: r.get(3)?,
            })
        })?;
        for p in rows {
            points.push(p?);
        }
    }
    points.reverse();
    Ok(points)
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
        |n| format!("{:.1} B/s", n as f64 * 1e6 / elapsed as f64),
    )
}

#[derive(Default)]
struct Usage {
    display: String,
    sort_name: String,
    ticks: i64,
    rss: i64,
    unknown: usize,
    known: usize,
}

fn process_report(
    db: &Connection,
    frame: i64,
    epoch: i64,
    total: i64,
    busy: i64,
    options: ReportOptions,
    text: &mut String,
) -> Result<()> {
    // One indexed lookup per process identity in this UTC day restores its most
    // recent state. A NULL RSS marks departure; a NULL CPU marks an unknown delta.
    let mut stmt = db.prepare(
        "SELECT p.pid,p.name,p.exe,c.cpu,c.rss,p.file_id FROM processes p CROSS JOIN changes c
        ON c.epoch=?1 AND c.proc=p.id AND c.frame=(SELECT frame FROM changes
        WHERE epoch=?1 AND proc=p.id AND frame<=?2 ORDER BY frame DESC LIMIT 1)
        WHERE c.rss IS NOT NULL",
    )?;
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
    for (_, u) in groups {
        let key = u.display;
        let cpu = if u.known == 0 {
            "unknown".into()
        } else {
            format!("{:.2} pp", 100.0 * u.ticks as f64 / total as f64)
        };
        let note = if u.unknown != 0 && u.known != 0 {
            " [partial CPU]"
        } else {
            ""
        };
        writeln!(
            text,
            "  {cpu:>9}  {:9.2} MiB  {key}{note}",
            u.rss as f64 / 1048576.
        )?;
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
    Ok(())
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
            let metrics = db
                .query_row(
                    "SELECT disk_read_bytes,disk_write_bytes,memory_some_us,memory_full_us FROM frame_metrics WHERE frame=?",
                    [f.id],
                    |row| Ok(Metrics {
                        disk_read_bytes: row.get(0)?,
                        disk_write_bytes: row.get(1)?,
                        memory_some_us: row.get(2)?,
                        memory_full_us: row.get(3)?,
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
        }
        text.push_str("Interfaces\n");
        let mut net =
            db.prepare("SELECT name,rx,tx FROM interfaces WHERE frame=? ORDER BY name")?;
        let mut rows = net.query([f.id])?;
        while let Some(r) = rows.next()? {
            writeln!(
                text,
                "  {}  RX {}  TX {}",
                label(r.get_ref(0)?.as_str()?),
                rate(r.get(1)?, elapsed),
                rate(r.get(2)?, elapsed)
            )?;
        }
        process_report(&db, f.id, epoch, total, busy, options, &mut text)?;
        return Ok(Detail { text });
    }
    Ok(Detail {
        text: format!(
            "Recording gap: no interval covers {} local.\n",
            local(at_us)
        ),
    })
}

fn percent(stall_us: Option<i64>, elapsed_us: i64) -> String {
    stall_us.map_or_else(
        || "unknown".into(),
        |us| format!("{:.2}%", 100.0 * us as f64 / elapsed_us as f64),
    )
}
