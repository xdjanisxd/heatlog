use crate::Result;
use crate::query::Point;
use crate::store::{partitions, reader, utc_day};
use rusqlite::{OptionalExtension, params};
use std::path::Path;

/// Returns the end time of the frame selected by `detail` at `at_us`.
/// If no frame covers the instant, returns the frame whose interval is closest.
pub fn frame_at_or_nearest(dir: &Path, at_us: i64) -> Result<Option<i64>> {
    let day = utc_day(at_us)?;
    let files = partitions(dir)?;
    // Match detail's lookup order and tie-breaking exactly. A later partition
    // can hold a record whose interval starts before the requested day.
    for (_, path) in files.iter().filter(|(d, _)| *d >= day) {
        let Some(db) = reader(path)? else { continue };
        let found = db
            .query_row(
                "SELECT end_us FROM frames WHERE end_us>=?1 AND
             (start_us<?1 OR start_us=end_us AND start_us=?1)
             ORDER BY end_us,id DESC LIMIT 1",
                [at_us],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }

    // The indexed predecessor by end is the closest interval ending before
    // the instant. For intervals starting after it, select the earliest start.
    let mut best: Option<(u128, i64)> = None;
    for (_, path) in files {
        let Some(db) = reader(&path)? else { continue };
        let before = db.query_row(
            "SELECT start_us,end_us FROM frames WHERE end_us<=? ORDER BY end_us DESC,id DESC LIMIT 1",
            [at_us], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ).optional()?;
        let after = db
            .query_row(
                "SELECT start_us,end_us FROM frames WHERE start_us>=? ORDER BY start_us,id LIMIT 1",
                [at_us],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        for (start, end) in [before, after].into_iter().flatten() {
            let distance = if at_us < start {
                (start as i128 - at_us as i128) as u128
            } else if at_us > end {
                (at_us as i128 - end as i128) as u128
            } else {
                0
            };
            if best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, end));
            }
        }
    }
    Ok(best.map(|(_, end)| end))
}

/// Fetches points with `after_end_us < end_us <= through_end_us`.
pub fn history_window(dir: &Path, after_end_us: i64, through_end_us: i64) -> Result<Vec<Point>> {
    history_inner(dir, after_end_us, through_end_us, None)
}

/// Fetches the first `limit` points in `(after_end_us, through_end_us]`.
pub fn history_forward(
    dir: &Path,
    after_end_us: i64,
    through_end_us: i64,
    limit: usize,
) -> Result<Vec<Point>> {
    history_inner(dir, after_end_us, through_end_us, Some(limit))
}

fn history_inner(
    dir: &Path,
    after_end_us: i64,
    through_end_us: i64,
    limit: Option<usize>,
) -> Result<Vec<Point>> {
    if after_end_us >= through_end_us {
        return Ok(Vec::new());
    }
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let first_day = utc_day(after_end_us)?;
    let last_day = utc_day(through_end_us)?;
    let mut points = Vec::new();
    for (_, path) in partitions(dir)?
        .into_iter()
        .filter(|(d, _)| *d >= first_day && *d <= last_day)
    {
        if limit.is_some_and(|n| points.len() >= n) {
            break;
        }
        let Some(db) = reader(&path)? else { continue };
        let remaining = limit
            .map(|n| n.saturating_sub(points.len()))
            .unwrap_or(usize::MAX);
        let mut stmt = db.prepare(
            "SELECT start_us,end_us,100.0*busy_ticks/total_ticks,100.0*ram_used/ram_total
             FROM frames WHERE end_us>?1 AND end_us<=?2 ORDER BY end_us,id LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                after_end_us,
                through_end_us,
                i64::try_from(remaining).unwrap_or(i64::MAX)
            ],
            |r| {
                Ok(Point {
                    start_us: r.get(0)?,
                    end_us: r.get(1)?,
                    cpu: r.get(2)?,
                    ram: r.get(3)?,
                })
            },
        )?;
        for point in rows {
            points.push(point?);
        }
    }
    if limit.is_none() {
        points.sort_by_key(|p| p.end_us);
    }
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "heatlog-timeline-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn add_frame(&self, start: i64, end: i64, reason: Option<&str>) {
            let day = utc_day(end).unwrap();
            let db = Connection::open(self.path().join(format!("{day}.sqlite3"))).unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS frames (
                id INTEGER PRIMARY KEY, start_us INTEGER NOT NULL, end_us INTEGER NOT NULL,
                reason TEXT, total_ticks INTEGER, busy_ticks INTEGER, ram_used INTEGER,
                ram_total INTEGER);
                CREATE INDEX IF NOT EXISTS frame_end ON frames(end_us);",
            )
            .unwrap();
            db.execute("INSERT INTO frames(start_us,end_us,reason,total_ticks,busy_ticks,ram_used,ram_total)
                VALUES(?,?,?,?,?,?,?)", rusqlite::params![start,end,reason,100,50,25,100]).unwrap();
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn selects_covering_gap_and_nearest_frame_at_boundaries() {
        let d = Scratch::new();
        d.add_frame(10, 20, None);
        d.add_frame(20, 30, Some("restart"));
        d.add_frame(40, 50, None);

        assert_eq!(frame_at_or_nearest(d.path(), 25).unwrap(), Some(30));
        // Frame starts are excluded by detail semantics, but remain distance 0.
        assert_eq!(frame_at_or_nearest(d.path(), 40).unwrap(), Some(50));
        assert_eq!(frame_at_or_nearest(d.path(), 35).unwrap(), Some(30));
        assert_eq!(frame_at_or_nearest(d.path(), 5).unwrap(), Some(20));
    }

    #[test]
    fn forward_history_obeys_strict_bounds_and_limit() {
        let d = Scratch::new();
        d.add_frame(1, 10, None);
        d.add_frame(10, 20, None);
        d.add_frame(20, 30, Some("gap"));
        d.add_frame(30, 40, None);
        let points = history_forward(d.path(), 10, 40, 2).unwrap();
        assert_eq!(
            points.iter().map(|p| p.end_us).collect::<Vec<_>>(),
            [20, 30]
        );
        assert_eq!(history_forward(d.path(), 10, 40, 0).unwrap().len(), 0);
    }
}
