use crate::Result;
use crate::store::{partitions, reader, utc_day};
use rusqlite::{OptionalExtension, named_params, params};
use std::collections::HashMap;
use std::path::Path;

/// An executable group. Identity is stable across changing display aliases.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Application {
    pub label: String,
    identity: Identity,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Identity {
    File(String),
    Name(String),
}

/// App resource use at an interval end. RAM is a percentage of machine RAM;
/// CPU is a percentage of aggregate machine CPU capacity.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplicationPoint {
    pub end_us: i64,
    pub cpu: Option<f64>,
    pub ram: Option<f64>,
    pub ram_bytes: Option<i64>,
}

fn app_identity(file_id: &str, name: &str) -> Identity {
    if file_id.is_empty() {
        Identity::Name(name.to_owned())
    } else {
        Identity::File(file_id.to_owned())
    }
}

fn app_label(file_id: &str, name: &str, exe: &str) -> String {
    if file_id.is_empty() {
        format!("{} [name only]", super::label(name))
    } else {
        super::label(exe)
    }
}

struct CoveringFrame {
    id: i64,
    epoch: Option<i64>,
    reason: Option<String>,
}

fn selected_frame(db: &rusqlite::Connection, at: i64) -> Result<Option<CoveringFrame>> {
    Ok(db
        .query_row(
            "SELECT id,epoch,reason FROM frames WHERE end_us>=?1 AND
        (start_us<?1 OR start_us=end_us AND start_us=?1) ORDER BY end_us,id DESC LIMIT 1",
            [at],
            |r| {
                Ok(CoveringFrame {
                    id: r.get(0)?,
                    epoch: r.get(1)?,
                    reason: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Search apps active in the saved sample interval covering `at_us`.
pub fn search_applications(dir: &Path, at_us: i64, text: &str) -> Result<Vec<Application>> {
    let needle = text.to_lowercase();
    let mut apps = HashMap::<Identity, String>::new();
    let at_day = utc_day(at_us)?;
    for (_day, path) in partitions(dir)?
        .into_iter()
        .filter(|(day, _)| *day >= at_day)
    {
        let Some(db) = reader(&path)? else { continue };
        let Some(selected) = selected_frame(&db, at_us)? else {
            continue;
        };
        // Match detail's first covering frame, including a saved gap.
        if selected.reason.is_some() {
            return Ok(Vec::new());
        }
        let Some(epoch) = selected.epoch else {
            return Ok(Vec::new());
        };
        let mut stmt = db.prepare(
            "SELECT p.name,p.exe,p.file_id FROM processes p JOIN changes c ON c.proc=p.id
             WHERE c.epoch=?1 AND c.rss IS NOT NULL AND c.frame=(SELECT max(c2.frame) FROM changes c2
               WHERE c2.epoch=?1 AND c2.proc=p.id AND c2.frame<=?2) ORDER BY p.name,p.exe,p.file_id",
        )?;
        let rows = stmt.query_map(params![epoch, selected.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (name, exe, file_id) = row?;
            let label = app_label(&file_id, &name, &exe);
            if !needle.is_empty()
                && !label.to_lowercase().contains(&needle)
                && !exe.to_lowercase().contains(&needle)
                && !name.to_lowercase().contains(&needle)
            {
                continue;
            }
            let id = app_identity(&file_id, &name);
            apps.entry(id)
                .and_modify(|old| {
                    if label < *old {
                        *old = label.clone();
                    }
                })
                .or_insert(label);
        }
        break;
    }
    let mut result: Vec<_> = apps
        .into_iter()
        .map(|(identity, label)| Application { label, identity })
        .collect();
    result.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then(a.label.cmp(&b.label))
            .then(a.identity.cmp(&b.identity))
    });
    Ok(result)
}

#[derive(Clone)]
struct ProcState {
    cpu: Option<i64>,
    rss: i64,
}

struct StoredFrame {
    id: i64,
    end: i64,
    epoch: Option<i64>,
    total_ticks: Option<i64>,
    ram_total: Option<i64>,
    reason: Option<String>,
}
struct FrameUsage {
    point_index: usize,
    frame_id: i64,
    total_ticks: i64,
    ram_total: i64,
}

/// Return one point for each saved frame in the inclusive end-time range.
/// Persisted process changes are replayed in batches per epoch, rather than
/// issuing a detail query for every frame.
pub fn application_history(
    dir: &Path,
    application: &Application,
    start_end_us: i64,
    last_end_us: i64,
) -> Result<Vec<ApplicationPoint>> {
    if start_end_us > last_end_us {
        return Ok(Vec::new());
    }
    let (file_id, name) = match &application.identity {
        Identity::File(id) => (Some(id.as_str()), None),
        Identity::Name(name) => (None, Some(name.as_str())),
    };
    let mut output = Vec::<ApplicationPoint>::new();
    let first_day = utc_day(start_end_us)?;
    let last_day = utc_day(last_end_us)?;
    for (_, path) in partitions(dir)?
        .into_iter()
        .filter(|(day, _)| *day >= first_day && *day <= last_day)
    {
        let Some(db) = reader(&path)? else { continue };
        let mut stmt = db.prepare("SELECT id,end_us,epoch,total_ticks,ram_total,reason FROM frames WHERE end_us>=?1 AND end_us<=?2 ORDER BY end_us,id")?;
        let frames: Vec<StoredFrame> = stmt
            .query_map(params![start_end_us, last_end_us], |r| {
                Ok(StoredFrame {
                    id: r.get(0)?,
                    end: r.get(1)?,
                    epoch: r.get(2)?,
                    total_ticks: r.get(3)?,
                    ram_total: r.get(4)?,
                    reason: r.get(5)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        let mut groups = HashMap::<i64, Vec<FrameUsage>>::new();
        let mut local_points = Vec::with_capacity(frames.len());
        for (idx, frame) in frames.iter().enumerate() {
            if frame.reason.is_some() {
                local_points.push(ApplicationPoint {
                    end_us: frame.end,
                    ram_bytes: None,
                    cpu: None,
                    ram: None,
                });
            } else if let (Some(epoch), Some(total)) = (frame.epoch, frame.total_ticks) {
                local_points.push(ApplicationPoint {
                    end_us: frame.end,
                    ram_bytes: None,
                    cpu: Some(0.0),
                    ram: frame
                        .ram_total
                        .is_some_and(|value| value > 0)
                        .then_some(0.0),
                });
                groups.entry(epoch).or_default().push(FrameUsage {
                    point_index: idx,
                    frame_id: frame.id,
                    total_ticks: total,
                    ram_total: frame.ram_total.unwrap_or(0),
                });
            } else {
                local_points.push(ApplicationPoint {
                    end_us: frame.end,
                    ram_bytes: None,
                    cpu: None,
                    ram: None,
                });
            }
        }
        let mut seed = db.prepare(
            "SELECT p.id,c.cpu,c.rss FROM processes p CROSS JOIN changes c
             ON c.proc=p.id AND c.epoch=:epoch AND c.frame=(
                 SELECT max(x.frame) FROM changes x
                 WHERE x.epoch=:epoch AND x.proc=p.id AND x.frame<:first
             )
             WHERE c.rss IS NOT NULL
               AND (p.file_id=:file_id OR (p.file_id='' AND p.name=:name))",
        )?;
        let mut changes = db.prepare(
            "SELECT c.frame,c.proc,c.cpu,c.rss FROM processes p CROSS JOIN changes c
             ON c.proc=p.id AND c.epoch=:epoch AND c.frame BETWEEN :first AND :last
             WHERE p.file_id=:file_id OR (p.file_id='' AND p.name=:name)
             ORDER BY c.frame,c.proc",
        )?;
        for (epoch, mut selected) in groups {
            // Replay in write order even if the wall clock moved backwards.
            selected.sort_by_key(|entry| entry.frame_id);
            let first = selected.first().unwrap().frame_id;
            let last = selected.last().unwrap().frame_id;
            let seed_rows = seed.query_map(
                named_params!{":epoch": epoch, ":first": first, ":file_id": file_id, ":name": name},
                |row| Ok((row.get(0)?, ProcState { cpu: row.get(1)?, rss: row.get(2)? })),
            )?;
            let mut states =
                seed_rows.collect::<std::result::Result<HashMap<i64, ProcState>, _>>()?;
            let mut change_rows = changes.query(named_params! {
                ":epoch": epoch, ":first": first, ":last": last, ":file_id": file_id, ":name": name,
            })?;
            let mut pending_change: Option<(i64, i64, Option<i64>, Option<i64>)> = None;
            for usage in selected {
                loop {
                    let event = if let Some(event) = pending_change.take() {
                        Some(event)
                    } else if let Some(row) = change_rows.next()? {
                        Some((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    } else {
                        None
                    };
                    let Some((change_frame, pid, cpu, rss)) = event else {
                        break;
                    };
                    if change_frame > usage.frame_id {
                        pending_change = Some((change_frame, pid, cpu, rss));
                        break;
                    }
                    if let Some(rss) = rss {
                        states.insert(pid, ProcState { cpu, rss });
                    } else {
                        states.remove(&pid);
                    }
                }
                if let Some(point) = local_points.get_mut(usage.point_index) {
                    let mut ticks = 0i64;
                    let mut rss = 0i64;
                    let mut unknown = false;
                    for state in states.values() {
                        if let Some(c) = state.cpu {
                            ticks = ticks.saturating_add(c);
                        } else {
                            unknown = true;
                        }
                        rss = rss.saturating_add(state.rss);
                    }
                    point.cpu = if unknown || usage.total_ticks <= 0 {
                        None
                    } else {
                        Some(100.0 * ticks as f64 / usage.total_ticks as f64)
                    };
                    point.ram_bytes = Some(rss);
                    point.ram = if usage.ram_total <= 0 {
                        None
                    } else {
                        Some(100.0 * rss as f64 / usage.ram_total as f64)
                    };
                }
            }
        }
        output.extend(local_points);
    }
    output.sort_by_key(|p| p.end_us);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{Application, Identity, application_history, search_applications};
    use rusqlite::Connection;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "heatlog-app-query-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> Scratch {
        let scratch = Scratch::new();
        let db = Connection::open(scratch.0.join("1970-01-01.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TABLE frames(id INTEGER PRIMARY KEY,start_us INTEGER,end_us INTEGER,reason TEXT,epoch INTEGER,elapsed_us INTEGER,total_ticks INTEGER,busy_ticks INTEGER,ram_used INTEGER,ram_total INTEGER,partial INTEGER,scan_us INTEGER,process_count INTEGER);
             CREATE TABLE processes(id INTEGER PRIMARY KEY,boot TEXT,pid INTEGER,start_ticks INTEGER,name TEXT,exe TEXT,file_id TEXT);
             CREATE TABLE changes(epoch INTEGER,proc INTEGER,frame INTEGER,cpu INTEGER,rss INTEGER,PRIMARY KEY(epoch,proc,frame)) WITHOUT ROWID;
             INSERT INTO frames VALUES(1,0,10,NULL,1,10,100,50,500,1000,0,1,1);
             INSERT INTO frames VALUES(2,10,20,NULL,1,10,100,50,500,1000,0,1,1);
             INSERT INTO frames VALUES(3,20,30,'restart',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
             INSERT INTO frames VALUES(4,30,40,NULL,4,10,100,50,500,1000,0,1,0);
             INSERT INTO processes VALUES(1,'boot',10,1,'daemon','/usr/bin/daemon','1:2');
             INSERT INTO changes VALUES(1,1,1,10,100);
             INSERT INTO changes VALUES(1,1,2,20,200);"
        ).unwrap();
        scratch
    }

    #[test]
    fn history_normalizes_cpu_and_rss_and_keeps_gaps_and_empty_apps() {
        let scratch = fixture();
        let app = Application {
            label: "/usr/bin/daemon".into(),
            identity: Identity::File("1:2".into()),
        };
        let points = application_history(&scratch.0, &app, 10, 40).unwrap();
        assert_eq!(points.len(), 4);
        assert_eq!(points[0].cpu, Some(10.0));
        assert_eq!(points[0].ram_bytes, Some(100));
        assert_eq!(points[0].ram, Some(10.0));
        assert_eq!(points[1].cpu, Some(20.0));
        assert_eq!(points[1].ram_bytes, Some(200));
        assert_eq!(points[1].ram, Some(20.0));
        assert_eq!(points[2].cpu, None);
        assert_eq!(points[2].ram_bytes, None);
        assert_eq!(points[2].ram, None);
        assert_eq!(points[3].cpu, Some(0.0));
        assert_eq!(points[3].ram_bytes, Some(0));
        assert_eq!(points[3].ram, Some(0.0));
    }

    #[test]
    fn search_uses_full_exe_and_stops_at_covering_gap() {
        let scratch = fixture();
        let apps = search_applications(&scratch.0, 10, "daemon").unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].label, "/usr/bin/daemon");
        assert!(
            search_applications(&scratch.0, 25, "daemon")
                .unwrap()
                .is_empty()
        );
    }
}
