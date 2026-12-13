//! Times are UTC Unix microseconds. Sample intervals are (start, end].
//! CPU ticks use the aggregate machine counter, across all cores.
#[derive(Debug, Clone)]
pub struct Sample {
    pub start_us: i64,
    pub end_us: i64,
    pub elapsed_us: i64, // actual monotonic elapsed time for rates
    pub boot_id: String,
    pub total_ticks: i64,
    pub busy_ticks: i64,
    pub ram_used: i64, // bytes
    pub ram_total: i64,
    pub metrics: Metrics,
    pub processes: Vec<Process>,
    pub interfaces: Vec<Interface>,
    pub partial: bool, // some procfs data was unreadable or reset
    pub scan_us: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Metrics {
    pub cpu_temp_milli_c: Option<i64>,
    pub disk_read_bytes: Option<i64>,
    pub disk_write_bytes: Option<i64>,
    pub memory_some_us: Option<i64>,
    pub memory_full_us: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Process {
    pub pid: i64,
    pub start_ticks: i64,
    pub name: String,
    pub exe: Option<String>, // executable path, comm fallback when unavailable
    pub exe_id: Option<(u64, u64)>, // executable device and inode
    pub cpu_ticks: Option<i64>, // delta, None when no comparable counter
    pub disk_read_bytes: Option<i64>, // per-process byte delta
    pub disk_write_bytes: Option<i64>,
    pub rss: i64, // bytes at interval end
}

#[derive(Debug, Clone)]
pub struct Interface {
    pub name: String,
    pub rx: Option<i64>, // byte delta; None for a new/reset counter
    pub tx: Option<i64>,
}

#[derive(Debug)]
pub enum Reading {
    Sample(Sample),
    Baseline {
        at_us: i64,
    },
    Gap {
        start_us: i64,
        end_us: i64,
        reason: String,
    },
}
