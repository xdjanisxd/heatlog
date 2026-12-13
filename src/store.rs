use crate::Result;
use crate::model::{Reading, Sample};
use chrono::{DateTime, Days, NaiveDate};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, ffi, params};
use std::collections::HashMap;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA: &str = "
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS frames (
 id INTEGER PRIMARY KEY, start_us INTEGER NOT NULL, end_us INTEGER NOT NULL,
 reason TEXT, epoch INTEGER, elapsed_us INTEGER, total_ticks INTEGER, busy_ticks INTEGER,
 ram_used INTEGER, ram_total INTEGER, partial INTEGER, scan_us INTEGER, process_count INTEGER
);
CREATE INDEX IF NOT EXISTS frame_end ON frames(end_us);
CREATE TABLE IF NOT EXISTS processes (
 id INTEGER PRIMARY KEY, boot TEXT NOT NULL, pid INTEGER NOT NULL, start_ticks INTEGER NOT NULL,
 name TEXT NOT NULL, exe TEXT NOT NULL, file_id TEXT NOT NULL, UNIQUE(boot,pid,start_ticks,name,exe,file_id)
);
CREATE TABLE IF NOT EXISTS changes (
 epoch INTEGER NOT NULL, proc INTEGER NOT NULL, frame INTEGER NOT NULL,
 cpu INTEGER, rss INTEGER, disk_read_bytes INTEGER, disk_write_bytes INTEGER,
 PRIMARY KEY(epoch,proc,frame)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS interfaces (
 frame INTEGER NOT NULL, name TEXT NOT NULL, rx INTEGER, tx INTEGER, PRIMARY KEY(frame,name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS frame_metrics (
 frame INTEGER PRIMARY KEY, disk_read_bytes INTEGER, disk_write_bytes INTEGER,
 memory_some_us INTEGER, memory_full_us INTEGER, cpu_temp_milli_c INTEGER
) WITHOUT ROWID;
COMMIT;
";

pub fn utc_day(us: i64) -> Result<NaiveDate> {
    Ok(DateTime::from_timestamp_micros(us)
        .ok_or("timestamp out of range")?
        .date_naive())
}

pub fn partitions(dir: &Path) -> Result<Vec<(NaiveDate, PathBuf)>> {
    let mut files = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(e.into()),
    };
    for item in entries {
        let item = item?;
        let path = item.path();
        if path.extension().and_then(|v| v.to_str()) != Some("sqlite3")
            || !item.file_type()?.is_file()
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(day) = NaiveDate::parse_from_str(stem, "%Y-%m-%d")
            && day.to_string() == stem
        {
            files.push((day, path));
        }
    }
    files.sort_unstable();
    Ok(files)
}

pub fn reader(path: &Path) -> Result<Option<Connection>> {
    let conn = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(_) if !path.try_exists()? => return Ok(None), // rotated after listing
        Err(e) => return Err(e.into()),
    };
    conn.busy_timeout(Duration::from_secs(2))?;
    Ok(has_frames(&conn)?.then_some(conn))
}

fn writable(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    // On Linux a read-only group cannot create SQLite sidecars. Keep them
    // across connection closes, including when inspecting yesterday on startup.
    let mut persist: libc::c_int = 1;
    let rc = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_PERSIST_WAL,
            std::ptr::from_mut(&mut persist).cast(),
        )
    };
    if rc != ffi::SQLITE_OK {
        return Err(ffi::Error::new(rc).into());
    }
    Ok(conn)
}

fn has_frames(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='frames')",
        [],
        |r| r.get(0),
    )?)
}

// Older daily partitions are upgraded in place as they are opened for writing.
// NULL is the historical value: old data did not record these metrics.
fn ensure_column(conn: &Connection, table: &str, column: &str, declaration: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == column) {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
        ))?;
    }
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    ensure_column(conn, "changes", "disk_read_bytes", "INTEGER")?;
    ensure_column(conn, "changes", "disk_write_bytes", "INTEGER")?;
    ensure_column(conn, "frame_metrics", "cpu_temp_milli_c", "INTEGER")?;
    Ok(())
}

fn prune(dir: &Path, day: NaiveDate) -> Result<()> {
    let oldest = day
        .checked_sub_days(Days::new(6))
        .ok_or("date out of range")?;
    for (date, path) in partitions(dir)? {
        if date < oldest {
            // Delete the main file last so a failed cleanup can be retried.
            for ext in ["sqlite3-wal", "sqlite3-shm", "sqlite3-journal"] {
                match fs::remove_file(path.with_extension(ext)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

struct Active {
    proc_id: i64,
    name: String,
    exe: Option<String>,
    exe_id: Option<(u64, u64)>,
    cpu: Option<i64>,
    rss: i64,
    disk_read_bytes: Option<i64>,
    disk_write_bytes: Option<i64>,
}

struct Day {
    date: NaiveDate,
    conn: Connection,
    epoch: Option<i64>,
    boot: String,
    active: HashMap<(i64, i64), Active>,
}

pub struct Writer {
    dir: PathBuf,
    _lock: File,
    day: Option<Day>,
    last_us: Option<i64>,
}

impl Writer {
    pub fn new(dir: &Path, now: i64) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = File::open(dir)?;
        // Directory lock survives SQLite rotation and is released on process exit.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "cannot lock collector directory {}: {}",
                dir.display(),
                std::io::Error::last_os_error()
            )
            .into());
        }
        prune(dir, utc_day(now)?)?;
        let mut last_us = None;
        for (_, path) in partitions(dir)?.into_iter().rev() {
            // Open for writing so SQLite can recover a hot journal after a crash.
            let conn = writable(&path)?;
            if has_frames(&conn)? {
                last_us = conn.query_row("SELECT max(end_us) FROM frames", [], |r| r.get(0))?;
                if last_us.is_some() {
                    break;
                }
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            _lock: lock,
            day: None,
            last_us,
        })
    }

    fn open_day(&mut self, end: i64) -> Result<&mut Day> {
        let date = utc_day(end)?;
        if self.day.as_ref().map(|d| d.date) != Some(date) {
            self.day.take();
            prune(&self.dir, date)?;
            let conn = writable(&self.dir.join(format!("{date}.sqlite3")))?;
            let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err("SQLite WAL is unavailable on this filesystem".into());
            }
            conn.execute_batch("PRAGMA wal_autocheckpoint=64; PRAGMA journal_size_limit=262144;")?;
            conn.execute_batch(SCHEMA)?;
            migrate(&conn)?;
            self.day = Some(Day {
                date,
                conn,
                epoch: None,
                boot: String::new(),
                active: HashMap::new(),
            });
        }
        Ok(self.day.as_mut().unwrap())
    }

    pub fn record(&mut self, reading: &Reading, recovery: &str) -> Result<()> {
        let last = self.last_us;
        match reading {
            Reading::Sample(sample) => {
                let day = self.open_day(sample.end_us)?;
                let tx = day.conn.transaction()?;
                if let Some(prev) = last.filter(|v| *v < sample.start_us) {
                    gap(&tx, prev, sample.start_us, recovery)?;
                }
                let id = tx.query_row("INSERT INTO frames(start_us,end_us,elapsed_us,total_ticks,busy_ticks,ram_used,ram_total,partial,scan_us,process_count)
                    VALUES(?,?,?,?,?,?,?,?,?,?) RETURNING id",
                    params![sample.start_us,sample.end_us,sample.elapsed_us,sample.total_ticks,sample.busy_ticks,sample.ram_used,sample.ram_total,sample.partial,sample.scan_us,sample.processes.len()],|r|r.get(0))?;
                let epoch = if day.boot == sample.boot_id {
                    day.epoch.unwrap_or(id)
                } else {
                    id
                };
                tx.execute("UPDATE frames SET epoch=? WHERE id=?", params![epoch, id])?;
                tx.execute(
                    "INSERT INTO frame_metrics(frame,disk_read_bytes,disk_write_bytes,memory_some_us,memory_full_us,cpu_temp_milli_c) VALUES(?,?,?,?,?,?)",
                    params![
                        id,
                        sample.metrics.disk_read_bytes,
                        sample.metrics.disk_write_bytes,
                        sample.metrics.memory_some_us,
                        sample.metrics.memory_full_us,
                        sample.metrics.cpu_temp_milli_c
                    ],
                )?;
                let next = save_processes(&tx, sample, id, epoch, &day.active)?;
                {
                    let mut insert = tx.prepare_cached("INSERT INTO interfaces VALUES(?,?,?,?)")?;
                    for net in &sample.interfaces {
                        insert.execute(params![id, net.name, net.rx, net.tx])?;
                    }
                }
                tx.commit()?;
                // Only publish the new cache once the entire sample is durable.
                day.active = next;
                day.boot.clone_from(&sample.boot_id);
                day.epoch = Some(epoch);
                self.last_us = Some(sample.end_us);
            }
            Reading::Baseline { at_us } => {
                let day = self.open_day(*at_us)?;
                let tx = day.conn.transaction()?;
                let start = last.unwrap_or(*at_us);
                gap(&tx, start.min(*at_us), start.max(*at_us), recovery)?;
                tx.commit()?;
                day.epoch = None;
                day.active.clear();
                self.last_us = Some(*at_us);
            }
            Reading::Gap {
                start_us,
                end_us,
                reason,
            } => {
                let day = self.open_day(*end_us)?;
                let tx = day.conn.transaction()?;
                if let Some(prev) = last.filter(|v| *v < *start_us) {
                    gap(&tx, prev, *start_us, recovery)?;
                }
                gap(&tx, *start_us, *end_us, reason)?;
                tx.commit()?;
                day.epoch = None;
                day.active.clear();
                self.last_us = Some(*end_us);
            }
        }
        Ok(())
    }
}

fn gap(tx: &Transaction<'_>, start: i64, end: i64, reason: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO frames(start_us,end_us,reason) VALUES(?,?,?)",
        params![start, end, reason],
    )?;
    Ok(())
}

fn save_processes(
    tx: &Transaction<'_>,
    sample: &Sample,
    id: i64,
    epoch: i64,
    active: &HashMap<(i64, i64), Active>,
) -> Result<HashMap<(i64, i64), Active>> {
    let mut lookup = tx.prepare_cached(
        "SELECT id FROM processes WHERE boot=? AND pid=? AND start_ticks=? AND name=? AND exe=? AND file_id=?",
    )?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO processes(boot,pid,start_ticks,name,exe,file_id) VALUES(?,?,?,?,?,?) RETURNING id",
    )?;
    let mut change = tx.prepare_cached("INSERT INTO changes(epoch,proc,frame,cpu,rss,disk_read_bytes,disk_write_bytes) VALUES(?,?,?,?,?,?,?)")?;
    let mut next = HashMap::with_capacity(sample.processes.len());
    for p in &sample.processes {
        let key = (p.pid, p.start_ticks);
        let prev = active.get(&key).filter(|_| epoch != id);
        let same =
            prev.filter(|old| old.name == p.name && old.exe == p.exe && old.exe_id == p.exe_id);
        let proc_id = if let Some(old) = same {
            old.proc_id
        } else {
            if let Some(old) = prev {
                change.execute(params![
                    epoch,
                    old.proc_id,
                    id,
                    None::<i64>,
                    None::<i64>,
                    None::<i64>,
                    None::<i64>
                ])?;
            }
            let file_id = p
                .exe_id
                .map(|(dev, ino)| format!("{dev}:{ino}"))
                .unwrap_or_default();
            let key_params = params![
                sample.boot_id,
                p.pid,
                p.start_ticks,
                p.name,
                p.exe.as_deref().unwrap_or(""),
                file_id
            ];
            match lookup.query_row(key_params, |r| r.get(0)).optional()? {
                Some(id) => id,
                None => insert.query_row(key_params, |r| r.get(0))?,
            }
        };
        if same.is_none_or(|old| {
            old.cpu != p.cpu_ticks
                || old.rss != p.rss
                || old.disk_read_bytes != p.disk_read_bytes
                || old.disk_write_bytes != p.disk_write_bytes
        }) {
            change.execute(params![
                epoch,
                proc_id,
                id,
                p.cpu_ticks,
                p.rss,
                p.disk_read_bytes,
                p.disk_write_bytes
            ])?;
        }
        next.insert(
            key,
            Active {
                proc_id,
                name: p.name.clone(),
                exe: p.exe.clone(),
                exe_id: p.exe_id,
                cpu: p.cpu_ticks,
                rss: p.rss,
                disk_read_bytes: p.disk_read_bytes,
                disk_write_bytes: p.disk_write_bytes,
            },
        );
    }
    if epoch != id {
        for (key, old) in active {
            if !next.contains_key(key) {
                change.execute(params![
                    epoch,
                    old.proc_id,
                    id,
                    None::<i64>,
                    None::<i64>,
                    None::<i64>,
                    None::<i64>
                ])?;
            }
        }
    }
    Ok(next)
}

#[cfg(test)]
mod tests;
