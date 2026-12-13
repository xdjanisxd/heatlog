use super::{Writer, partitions, utc_day};
use crate::model::{Interface, Metrics, Process, Reading, Sample};
use crate::query::{
    ReportOptions, SortField, SortOrder, detail, detail_with_options, history, peaks,
};
use chrono::{NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "heatlog-store-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const S: i64 = 1_000_000;
fn sample(start: i64, end: i64, procs: Vec<Process>) -> Sample {
    Sample {
        start_us: start,
        end_us: end,
        elapsed_us: end - start,
        boot_id: "boot-a".into(),
        total_ticks: 100,
        busy_ticks: 70,
        ram_used: 50 * 1024 * 1024,
        ram_total: 200 * 1024 * 1024,
        metrics: Metrics::default(),
        processes: procs,
        interfaces: vec![],
        partial: false,
        scan_us: 100,
    }
}
fn proc(
    pid: i64,
    ticks: Option<i64>,
    rss: i64,
    name: &str,
    exe: Option<&str>,
    id: Option<(u64, u64)>,
) -> Process {
    Process {
        pid,
        start_ticks: 10,
        name: name.into(),
        exe: exe.map(str::to_owned),
        exe_id: id,
        cpu_ticks: ticks,
        disk_read_bytes: None,
        disk_write_bytes: None,
        rss,
    }
}
fn put(w: &mut Writer, s: Sample) {
    w.record(&Reading::Sample(s), "resume").unwrap();
}
fn dbpath(dir: &Path, day: &str) -> PathBuf {
    dir.join(format!("{day}.sqlite3"))
}

#[test]
fn frame_metrics_round_trip_and_legacy_detail() {
    let d = Scratch::new();
    let mut writer = Writer::new(d.path(), 2 * S).unwrap();
    let mut s = sample(S, 2 * S, vec![]);
    s.metrics = Metrics {
        cpu_temp_milli_c: Some(48_250),
        disk_read_bytes: Some(4096),
        disk_write_bytes: None,
        memory_some_us: Some(125_000),
        memory_full_us: Some(25_000),
    };
    put(&mut writer, s);
    let report = detail(d.path(), 2 * S, false).unwrap().text;
    assert!(
        report.contains("Disk   Read 4.00 KiB/s  Write unknown"),
        "{report}"
    );
    assert!(
        report.contains("Memory PSI   Some 12.50%  Full 2.50%"),
        "{report}"
    );
    drop(writer);

    let c = Connection::open(dbpath(d.path(), "1970-01-01")).unwrap();
    c.execute_batch("DROP TABLE frame_metrics;").unwrap();
    drop(c);
    let report = detail(d.path(), 2 * S, false).unwrap().text;
    assert!(report.contains("CPU 70.00%"), "{report}");
    assert!(!report.contains("Disk"), "{report}");

    let mut writer = Writer::new(d.path(), 2 * S).unwrap();
    put(&mut writer, sample(2 * S, 3 * S, vec![]));
    let report = detail(d.path(), 3 * S, false).unwrap().text;
    assert!(
        report.contains("Disk   Read unknown  Write unknown"),
        "{report}"
    );
}

#[test]
fn additive_migration_adds_new_columns_and_preserves_old_rows() {
    let d = Scratch::new();
    let path = dbpath(d.path(), "1970-01-01");
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE frames(id INTEGER PRIMARY KEY,start_us INTEGER NOT NULL,end_us INTEGER NOT NULL,reason TEXT,epoch INTEGER,elapsed_us INTEGER,total_ticks INTEGER,busy_ticks INTEGER,ram_used INTEGER,ram_total INTEGER,partial INTEGER,scan_us INTEGER,process_count INTEGER);
         CREATE TABLE processes(id INTEGER PRIMARY KEY,boot TEXT NOT NULL,pid INTEGER NOT NULL,start_ticks INTEGER NOT NULL,name TEXT NOT NULL,exe TEXT NOT NULL,file_id TEXT NOT NULL,UNIQUE(boot,pid,start_ticks,name,exe,file_id));
         CREATE TABLE changes(epoch INTEGER NOT NULL,proc INTEGER NOT NULL,frame INTEGER NOT NULL,cpu INTEGER,rss INTEGER,PRIMARY KEY(epoch,proc,frame)) WITHOUT ROWID;
         CREATE TABLE interfaces(frame INTEGER NOT NULL,name TEXT NOT NULL,rx INTEGER,tx INTEGER,PRIMARY KEY(frame,name)) WITHOUT ROWID;
         CREATE TABLE frame_metrics(frame INTEGER PRIMARY KEY,disk_read_bytes INTEGER,disk_write_bytes INTEGER,memory_some_us INTEGER,memory_full_us INTEGER) WITHOUT ROWID;
         INSERT INTO frames(id,start_us,end_us) VALUES(1,0,1000000);
         INSERT INTO frame_metrics(frame,disk_read_bytes) VALUES(1,123);",
    )
    .unwrap();
    drop(c);

    let mut writer = Writer::new(d.path(), 2 * S).unwrap();
    let mut s = sample(S, 2 * S, vec![]);
    s.metrics.cpu_temp_milli_c = Some(51_000);
    put(&mut writer, s);
    let c = Connection::open(path).unwrap();
    let rows: (Option<i64>, Option<i64>) = c
        .query_row(
            "SELECT (SELECT cpu_temp_milli_c FROM frame_metrics WHERE frame=1),(SELECT disk_read_bytes FROM frame_metrics WHERE frame=1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (None, Some(123)));
    let migrated: Option<i64> = c
        .query_row(
            "SELECT cpu_temp_milli_c FROM frame_metrics WHERE frame=2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(migrated, Some(51_000));
}

#[test]
fn process_disk_deltas_are_saved_only_when_the_process_changes() {
    let d = Scratch::new();
    let mut writer = Writer::new(d.path(), S).unwrap();
    let mut p = proc(11, Some(1), 100, "reader", Some("/reader"), Some((1, 11)));
    p.disk_read_bytes = Some(4096);
    p.disk_write_bytes = Some(8);
    put(&mut writer, sample(S, 2 * S, vec![p.clone()]));
    put(&mut writer, sample(2 * S, 3 * S, vec![p.clone()]));
    p.disk_read_bytes = Some(8192);
    put(&mut writer, sample(3 * S, 4 * S, vec![p]));

    let c = Connection::open(dbpath(d.path(), "1970-01-01")).unwrap();
    let conn = c
        .prepare("SELECT disk_read_bytes,disk_write_bytes FROM changes ORDER BY frame")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect::<Vec<_>>();
    assert_eq!(conn, vec![(Some(4096), Some(8)), (Some(8192), Some(8))]);
}

#[test]
fn stores_and_restores_all_process_states_and_identity_changes() {
    let d = Scratch::new();
    let mut w = Writer::new(d.path(), 1_700_000_000 * S).unwrap();
    put(
        &mut w,
        sample(
            10 * S,
            11 * S,
            vec![
                proc(1, Some(0), 0, "zero", Some("/zero"), Some((1, 1))),
                proc(2, None, 2, "unknown", None, None),
                proc(3, Some(7), 3, "gone", Some("/gone"), Some((1, 3))),
                proc(4, Some(4), 4, "shared", Some("/a"), Some((5, 9))),
                proc(5, Some(5), 5, "shared", Some("/alias"), Some((5, 9))),
                proc(6, Some(6), 6, "samepath", Some("/a"), Some((5, 10))),
            ],
        ),
    );
    put(
        &mut w,
        sample(
            11 * S,
            12 * S,
            vec![
                proc(1, Some(0), 0, "zero", Some("/zero"), Some((1, 1))),
                proc(2, None, 2, "unknown", None, None),
                proc(4, Some(4), 4, "shared", Some("/a"), Some((5, 9))),
                proc(5, Some(5), 5, "shared", Some("/alias"), Some((5, 9))),
                proc(6, Some(6), 6, "samepath", Some("/a"), Some((5, 10))),
            ],
        ),
    );
    put(
        &mut w,
        sample(
            12 * S,
            13 * S,
            vec![
                proc(1, Some(0), 0, "zero", Some("/zero"), Some((1, 1))),
                proc(2, None, 2, "unknown", None, None),
                proc(3, Some(8), 8, "gone", Some("/gone"), Some((1, 3))), // exited, then reappeared
                proc(4, Some(9), 9, "renamed", Some("/renamed"), Some((9, 9))), // same PID/start, changed metadata
                proc(5, Some(5), 5, "shared", Some("/alias"), Some((5, 9))),
                proc(6, Some(6), 6, "samepath", Some("/a"), Some((5, 10))),
            ],
        ),
    );
    let p = dbpath(d.path(), "1970-01-01");
    let c = Connection::open(p).unwrap();
    let counts:(i64,i64,i64)=c.query_row("SELECT (SELECT count(*) FROM processes),(SELECT count(*) FROM changes),(SELECT count(*) FROM frames)",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(counts.0, 7); // metadata revision creates a new identity; aliases stay separate
    assert_eq!(counts.1, 10);
    let departed: i64 = c
        .query_row("SELECT count(*) FROM changes WHERE rss IS NULL", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(departed, 2);
    let restored = detail(d.path(), 13 * S, true).unwrap().text;
    assert!(restored.contains("zero"));
    assert!(restored.contains("unknown"));
    assert!(restored.contains("gone"));
    assert!(restored.contains("renamed"));
    assert!(!restored.contains("worker"));
    assert!(
        !detail(d.path(), 11 * S + 1, true)
            .unwrap()
            .text
            .contains("gone")
    );
    assert!(
        detail(d.path(), 12 * S + 1, true)
            .unwrap()
            .text
            .contains("gone")
    );
}

#[test]
fn pid_reuse_is_a_new_process_and_reports_both_at_respective_frames() {
    let d = Scratch::new();
    let mut w = Writer::new(d.path(), 0).unwrap();
    put(
        &mut w,
        sample(
            S,
            2 * S,
            vec![proc(77, Some(2), 1024, "old", Some("/old"), Some((1, 1)))],
        ),
    );
    let mut new = proc(77, Some(3), 2048, "new", Some("/new"), Some((1, 2)));
    new.start_ticks = 11;
    put(&mut w, sample(2 * S, 3 * S, vec![new]));
    let c = Connection::open(dbpath(d.path(), "1970-01-01")).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM processes WHERE pid=77", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 2);
    assert!(detail(d.path(), S + 1, true).unwrap().text.contains("old"));
    let latest = detail(d.path(), 3 * S, true).unwrap().text;
    assert!(latest.contains("new"));
    assert!(!latest.contains("old"));
}

#[test]
fn query_reports_cpu_points_rss_bytes_network_rates_and_local_time_previous_day() {
    let d = Scratch::new();
    // Query a local 2026-12-09 instant stored in the 2026-12-08 UTC partition.
    let start = Utc
        .with_ymd_and_hms(2026, 12, 8, 22, 32, 0)
        .unwrap()
        .timestamp_micros();
    let end = start + 2 * S;
    let query = chrono::FixedOffset::east_opt(3 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 12, 9, 1, 32, 1)
        .unwrap()
        .timestamp_micros();
    let mut w = Writer::new(d.path(), start).unwrap();
    let mut s = sample(
        start,
        end,
        vec![
            proc(
                1,
                Some(42),
                10 * 1024 * 1024,
                "worker",
                Some("/worker"),
                Some((1, 2)),
            ),
            proc(
                2,
                Some(0),
                1024 * 1024,
                "other",
                Some("/other"),
                Some((1, 3)),
            ),
        ],
    );
    s.interfaces = vec![Interface {
        name: "eth0".into(),
        rx: Some(1000),
        tx: None,
    }];
    put(&mut w, s);
    let report = detail(d.path(), query, true).unwrap().text;
    assert!(report.contains("CPU 70.00%"));
    assert!(report.contains("42.00 pp"));
    assert!(report.contains("10.00 MiB"));
    assert!(report.contains("RX 500.0 B/s"));
    assert!(report.contains("TX unknown"));
    assert!(report.contains("Unattributed CPU: 28.00 pp"));
    assert!(report.contains("Interval"));
    let parts = partitions(d.path()).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].0, NaiveDate::from_ymd_opt(2026, 12, 8).unwrap());
    assert_eq!(history(d.path(), end, 10).unwrap().len(), 1);
    assert!(peaks(d.path(), start, 1).unwrap().contains("70.00%"));
}

#[test]
fn query_groups_hardlink_aliases_but_keeps_same_path_different_inode_separate() {
    let d = Scratch::new();
    let start = Utc
        .with_ymd_and_hms(2026, 12, 8, 12, 0, 0)
        .unwrap()
        .timestamp_micros();
    let mut w = Writer::new(d.path(), start).unwrap();
    put(
        &mut w,
        sample(
            start,
            start + S,
            vec![
                proc(1, Some(4), 1024, "alias-a", Some("/one"), Some((7, 50))),
                proc(2, Some(5), 1024, "alias-b", Some("/two"), Some((7, 50))),
                proc(3, Some(6), 1024, "distinct", Some("/one"), Some((7, 51))),
            ],
        ),
    );
    let report = detail(d.path(), start + S, false).unwrap().text;
    assert!(report.contains("9.00 pp"));
    assert!(report.contains("6.00 pp"));
    assert_eq!(
        report.matches("/one").count(),
        2,
        "different inodes with the same path remain separate rows"
    );
}

#[test]
fn detail_sorts_applications_and_processes_by_name_cpu_and_ram() {
    let d = Scratch::new();
    let start = 1_700_000_000 * S;
    let end = start + S;
    let mut w = Writer::new(d.path(), start).unwrap();
    put(
        &mut w,
        sample(
            start,
            end,
            vec![
                proc(1, Some(0), 100, "zulu", Some("/extra/Alpha"), Some((1, 1))),
                proc(2, Some(9), 200, "alpha", Some("/bin/Zulu"), Some((1, 2))),
                proc(3, None, 300, "beta", None, None),
            ],
        ),
    );

    for (by_process, field, ascending, expected) in [
        (false, SortField::Cpu, false, [1, 0, 2]),
        (false, SortField::Cpu, true, [0, 1, 2]),
        (false, SortField::Ram, false, [2, 1, 0]),
        (false, SortField::Ram, true, [0, 1, 2]),
        (false, SortField::Name, false, [1, 2, 0]),
        (false, SortField::Name, true, [0, 2, 1]),
        (true, SortField::Name, false, [0, 2, 1]),
        (true, SortField::Name, true, [1, 2, 0]),
    ] {
        let options = ReportOptions {
            by_process,
            sort: Some(SortOrder { field, ascending }),
        };
        let report = detail_with_options(d.path(), end, options).unwrap().text;
        let positions = ["/extra/Alpha", "/bin/Zulu", "beta [name only]"]
            .map(|name| report.find(name).unwrap());
        let [first, second, third] = expected.map(|index| positions[index]);
        assert!(first < second && second < third, "{report}");
    }
}

#[test]
fn detail_reports_process_and_aggregated_application_disk_rates_and_sorts() {
    let d = Scratch::new();
    let start = 1_700_000_000 * S;
    let end = start + S;
    let mut a = proc(1, Some(1), 100, "one", Some("/apps/tool"), Some((1, 8)));
    a.disk_read_bytes = Some(2048);
    a.disk_write_bytes = Some(1024);
    let mut b = proc(2, Some(1), 100, "two", Some("/apps/tool"), Some((1, 8)));
    b.disk_read_bytes = Some(2048);
    let mut c = proc(
        3,
        Some(1),
        100,
        "unknown",
        Some("/apps/other"),
        Some((1, 9)),
    );
    c.disk_read_bytes = Some(0);
    c.disk_write_bytes = Some(0);
    let mut w = Writer::new(d.path(), start).unwrap();
    put(&mut w, sample(start, end, vec![a, b, c]));

    let app_report = detail(d.path(), end, false).unwrap().text;
    assert!(app_report.contains("Read 4.00 KiB/s"), "{app_report}");
    assert!(
        app_report.contains("Write 1.00 KiB/s partial"),
        "{app_report}"
    );
    let process_report = detail(d.path(), end, true).unwrap().text;
    assert!(
        process_report.contains("Read 2.00 KiB/s"),
        "{process_report}"
    );
    assert!(process_report.contains("Write unknown"), "{process_report}");

    let structured = detail_with_options(
        d.path(),
        end,
        ReportOptions {
            by_process: false,
            sort: None,
        },
    )
    .unwrap();
    let tool = structured
        .rows
        .iter()
        .find(|row| row.name == "/apps/tool")
        .unwrap();
    assert_eq!(tool.cpu_percent_points, Some(2.0));
    assert!(!tool.cpu_partial);
    assert_eq!(tool.ram_bytes, 200);
    assert_eq!(tool.disk_read_bytes_per_sec, Some(4096.0));
    assert_eq!(tool.disk_write_bytes_per_sec, Some(1024.0));
    assert!(!tool.read_partial);
    assert!(tool.write_partial);
    let other = structured
        .rows
        .iter()
        .find(|row| row.name == "/apps/other")
        .unwrap();
    assert_eq!(other.disk_read_bytes_per_sec, Some(0.0));
    assert_eq!(other.disk_write_bytes_per_sec, Some(0.0));

    let sorted = detail_with_options(
        d.path(),
        end,
        ReportOptions {
            by_process: false,
            sort: Some(SortOrder {
                field: SortField::DiskRead,
                ascending: false,
            }),
        },
    )
    .unwrap()
    .text;
    assert!(
        sorted.find("/apps/tool").unwrap() < sorted.find("/apps/other").unwrap(),
        "{sorted}"
    );
}

#[test]
fn utc_rollover_prunes_on_open_and_on_day_change_at_seven_day_boundary() {
    let d = Scratch::new();
    for day in [
        "2026-12-01",
        "2026-12-02",
        "2026-12-03",
        "2026-12-04",
        "2026-12-05",
        "2026-12-06",
        "2026-12-07",
        "2026-12-08",
    ] {
        let c = Connection::open(dbpath(d.path(), day)).unwrap();
        c.execute_batch("CREATE TABLE frames(id INTEGER PRIMARY KEY,start_us INTEGER NOT NULL,end_us INTEGER NOT NULL,reason TEXT,epoch INTEGER,elapsed_us INTEGER,total_ticks INTEGER,busy_ticks INTEGER,ram_used INTEGER,ram_total INTEGER,partial INTEGER,scan_us INTEGER,process_count INTEGER); INSERT INTO frames(start_us,end_us) VALUES(0,0);").unwrap();
    }
    let now = Utc
        .with_ymd_and_hms(2026, 12, 8, 0, 0, 0)
        .unwrap()
        .timestamp_micros();
    let mut w = Writer::new(d.path(), now).unwrap();
    let days: Vec<_> = partitions(d.path())
        .unwrap()
        .into_iter()
        .map(|(d, _)| d.to_string())
        .collect();
    assert_eq!(
        days,
        vec![
            "2026-12-02",
            "2026-12-03",
            "2026-12-04",
            "2026-12-05",
            "2026-12-06",
            "2026-12-07",
            "2026-12-08"
        ]
    );
    let end = Utc
        .with_ymd_and_hms(2026, 12, 9, 0, 0, 0)
        .unwrap()
        .timestamp_micros();
    put(&mut w, sample(end - S, end, vec![]));
    let days: Vec<_> = partitions(d.path())
        .unwrap()
        .into_iter()
        .map(|(d, _)| d.to_string())
        .collect();
    assert_eq!(
        days,
        vec![
            "2026-12-03",
            "2026-12-04",
            "2026-12-05",
            "2026-12-06",
            "2026-12-07",
            "2026-12-08",
            "2026-12-09"
        ]
    );
    assert_eq!(
        utc_day(end).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()
    );
}

#[test]
fn wal_reader_keeps_a_stable_snapshot_while_writer_commits_and_refreshes_afterward() {
    let d = Scratch::new();
    let start = Utc
        .with_ymd_and_hms(2026, 12, 8, 12, 0, 0)
        .unwrap()
        .timestamp_micros();
    let mut w = Writer::new(d.path(), start).unwrap();
    put(&mut w, sample(start, start + S, vec![]));
    let p = dbpath(d.path(), "2026-12-08");
    // The query layer's read-only opener must work while the writer keeps the
    // live partition open, and its transaction must retain the old WAL view.
    let mut read = super::reader(&p).unwrap().unwrap();
    let mode: String = read
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    let tx = read
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .unwrap();
    let before: i64 = tx
        .query_row("SELECT count(*) FROM frames", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, 1);
    put(&mut w, sample(start + S, start + 2 * S, vec![]));
    let during: i64 = tx
        .query_row("SELECT count(*) FROM frames", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        during, 1,
        "existing read transaction should retain its snapshot"
    );
    tx.commit().unwrap();
    let after: i64 = read
        .query_row("SELECT count(*) FROM frames", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        after, 2,
        "a new read after releasing the snapshot should see the commit"
    );
    assert_eq!(history(d.path(), start + 2 * S, 10).unwrap().len(), 2);
    drop(w);
    // Closed partitions remain queryable through the same read-only entrypoint.
    assert!(super::reader(&p).unwrap().is_some());
    assert!(
        detail(d.path(), start + 2 * S, true)
            .unwrap()
            .text
            .contains("Interval")
    );
}

#[test]
fn pruning_removes_expired_database_and_its_wal_sidecars_only() {
    let d = Scratch::new();
    let old = dbpath(d.path(), "2026-12-01");
    let keep = dbpath(d.path(), "2026-12-02");
    for p in [&old, &keep] {
        Connection::open(p)
            .unwrap()
            .execute_batch(
                "CREATE TABLE frames(id INTEGER PRIMARY KEY,start_us INTEGER,end_us INTEGER);",
            )
            .unwrap();
    }
    for ext in ["sqlite3-wal", "sqlite3-shm"] {
        fs::write(old.with_extension(ext), b"sidecar").unwrap();
        fs::write(keep.with_extension(ext), b"sidecar").unwrap();
    }
    let now = Utc
        .with_ymd_and_hms(2026, 12, 8, 0, 0, 0)
        .unwrap()
        .timestamp_micros();
    let _w = Writer::new(d.path(), now).unwrap();
    assert!(!old.exists());
    assert!(!old.with_extension("sqlite3-wal").exists());
    assert!(!old.with_extension("sqlite3-shm").exists());
    assert!(keep.exists());
    assert!(keep.with_extension("sqlite3-wal").exists());
    assert!(keep.with_extension("sqlite3-shm").exists());
}

#[test]
fn full_database_sample_is_atomic_and_writer_recovers_after_capacity_returns() {
    let d = Scratch::new();
    let mut w = Writer::new(d.path(), 0).unwrap();
    put(
        &mut w,
        sample(
            S,
            2 * S,
            vec![proc(1, Some(1), 1, "old", Some("/old"), Some((1, 1)))],
        ),
    );
    let c = &w.day.as_ref().unwrap().conn;
    c.pragma_update(None, "max_page_count", 2).unwrap();
    let huge = "x".repeat(2 * 1024 * 1024);
    let mut s = sample(
        2 * S,
        3 * S,
        vec![proc(1, Some(2), 2, "new", Some("/new"), Some((1, 2)))],
    );
    s.processes
        .push(proc(2, Some(3), 3, &huge, Some("/huge"), Some((1, 3))));
    assert!(w.record(&Reading::Sample(s), "resume").is_err());
    let c = &w.day.as_ref().unwrap().conn;
    let frames: i64 = c
        .query_row("SELECT count(*) FROM frames", [], |r| r.get(0))
        .unwrap();
    assert_eq!(frames, 1);
    let processes: i64 = c
        .query_row("SELECT count(*) FROM processes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(processes, 1);
    c.pragma_update(None, "max_page_count", 10000).unwrap();
    put(
        &mut w,
        sample(
            3 * S,
            4 * S,
            vec![proc(1, Some(4), 4, "new", Some("/new"), Some((1, 2)))],
        ),
    );
    let c = &w.day.as_ref().unwrap().conn;
    let frames: i64 = c
        .query_row("SELECT count(*) FROM frames", [], |r| r.get(0))
        .unwrap();
    assert_eq!(frames, 3);
    let gaps: i64 = c
        .query_row(
            "SELECT count(*) FROM frames WHERE reason IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gaps, 1);
    assert!(
        detail(d.path(), 3 * S, true)
            .unwrap()
            .text
            .contains("Recording gap")
    );
    assert!(detail(d.path(), 4 * S, true).unwrap().text.contains("new"));
}
