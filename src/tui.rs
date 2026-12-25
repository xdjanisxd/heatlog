use std::io::{self, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, Utc};

use crate::query::apps::{Application, ApplicationPoint, application_history, search_applications};
use crate::query::timeline::{frame_at_or_nearest, history_forward, history_window, latest_end};
use crate::query::{
    DetailRow, Point, ReportOptions, SortField, SortOrder, detail_with_options, history,
};

mod chart;
mod focus;
mod input;
mod panels;

use focus::Focus;
use panels::Panel;

use chart::{LABEL_WIDTH, SELECTED_COLOR, bucket_ranges, percent_chart, rate_chart};
use input::{Input, Key};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const STDIN: libc::c_int = libc::STDIN_FILENO;
const STDOUT: libc::c_int = libc::STDOUT_FILENO;
const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn run(dir: &Path) -> crate::Result<()> {
    let mut terminal = Terminal::open()?;
    let mut size = terminal_size()?;
    let mut timeline = Timeline::open(dir, size.0.saturating_sub(LABEL_WIDTH + 12).max(1))?;
    let mut input = Input::default();
    let mut bytes = [0_u8; 32];
    let mut last_live_poll = Instant::now();

    loop {
        terminal.draw(&timeline.lines(size), size.1)?;
        loop {
            let Some(len) = read_keys(&mut bytes)? else {
                return Ok(());
            };
            let mut redraw = false;
            if len == 0
                && let Some(key) = input.idle()
            {
                redraw |= timeline.update(dir, key, size.1)?;
            }
            if len == 0 && last_live_poll.elapsed() >= Duration::from_secs(1) {
                last_live_poll = Instant::now();
                redraw |= timeline.poll_live(dir)?;
            }
            for &byte in &bytes[..len] {
                if let Some(key) = input.decode(byte, timeline.editing()) {
                    if key == Key::Quit {
                        return Ok(());
                    }
                    redraw |= timeline.update(dir, key, size.1)?;
                }
            }

            let new_size = terminal_size()?;
            if redraw || new_size != size {
                size = new_size;
                timeline.page_size = size.0.saturating_sub(LABEL_WIDTH + 12).max(1);
                break;
            }
        }
    }
}

struct Terminal {
    saved: libc::termios,
    signals: [libc::sighandler_t; SIGNALS.len()],
    out: io::StdoutLock<'static>,
}

impl Terminal {
    fn open() -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(io::Error::other(
                "heatlog tui requires an interactive terminal",
            ));
        }

        let mut saved = MaybeUninit::uninit();
        // The termios value is initialized by tcgetattr on success.
        check(unsafe { libc::tcgetattr(STDIN, saved.as_mut_ptr()) })?;
        let saved = unsafe { saved.assume_init() };
        let mut raw = saved;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN | libc::ISIG);
        raw.c_iflag &= !(libc::ICRNL | libc::IXON);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        INTERRUPTED.store(false, Ordering::Relaxed);
        let signals = SIGNALS.map(|signal| unsafe {
            libc::signal(signal, interrupt as *const () as libc::sighandler_t)
        });

        let mut terminal = Self {
            saved,
            signals,
            out: io::stdout().lock(),
        };
        if signals.contains(&libc::SIG_ERR) {
            return Err(io::Error::last_os_error());
        }
        check(unsafe { libc::tcsetattr(STDIN, libc::TCSANOW, &raw) })?;
        terminal.out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?7l")?;
        terminal.out.flush()?;
        Ok(terminal)
    }

    fn draw(&mut self, lines: &[String], height: usize) -> io::Result<()> {
        let mut output = String::from("\x1b[H\x1b[J");
        for (index, line) in lines.iter().take(height).enumerate() {
            if index > 0 {
                output.push_str("\x1b[E");
            }
            output.push_str(line);
        }
        self.out.write_all(output.as_bytes())?;
        self.out.flush()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.out.write_all(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = self.out.flush();
        unsafe {
            libc::tcsetattr(STDIN, libc::TCSANOW, &self.saved);
            for (signal, previous) in SIGNALS.into_iter().zip(self.signals) {
                if previous != libc::SIG_ERR {
                    libc::signal(signal, previous);
                }
            }
        }
    }
}

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

fn check(status: libc::c_int) -> io::Result<()> {
    if status == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn terminal_size() -> io::Result<(usize, usize)> {
    let mut size = MaybeUninit::<libc::winsize>::uninit();
    check(unsafe { libc::ioctl(STDOUT, libc::TIOCGWINSZ, size.as_mut_ptr()) })?;
    let size = unsafe { size.assume_init() };
    // Some pseudoterminals have no dimensions configured yet.
    let cols = if size.ws_col == 0 { 80 } else { size.ws_col };
    let rows = if size.ws_row == 0 { 24 } else { size.ws_row };
    Ok((cols.into(), rows.into()))
}

fn read_keys(bytes: &mut [u8]) -> io::Result<Option<usize>> {
    let mut fd = libc::pollfd {
        fd: STDIN,
        events: libc::POLLIN,
        revents: 0,
    };
    let status = unsafe { libc::poll(&mut fd, 1, 200) };
    if INTERRUPTED.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if status == -1 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(Some(0))
        } else {
            Err(error)
        };
    }
    if status == 0 {
        return Ok(Some(0));
    }
    if fd.revents & libc::POLLIN == 0 {
        return Ok(None);
    }
    let count = unsafe { libc::read(STDIN, bytes.as_mut_ptr().cast(), bytes.len()) };
    match count {
        -1 => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(Some(0))
            } else {
                Err(error)
            }
        }
        0 => Ok(None),
        count => Ok(Some(count as usize)),
    }
}

#[derive(Clone, Copy)]
enum Zoom {
    Samples,
    TenMinutes,
    Hour,
    Day,
}

impl Zoom {
    fn step(self, key: Key) -> Option<Self> {
        match (self, key) {
            (Self::Samples, Key::ZoomOut) => Some(Self::TenMinutes),
            (Self::TenMinutes, Key::ZoomOut) => Some(Self::Hour),
            (Self::Hour, Key::ZoomOut) => Some(Self::Day),
            (Self::Day, Key::ZoomIn) => Some(Self::Hour),
            (Self::Hour, Key::ZoomIn) => Some(Self::TenMinutes),
            (Self::TenMinutes, Key::ZoomIn) => Some(Self::Samples),
            _ => None,
        }
    }

    fn duration(self) -> Option<i64> {
        let seconds = match self {
            Self::Samples => return None,
            Self::TenMinutes => 600,
            Self::Hour => 3600,
            Self::Day => 86400,
        };
        Some(seconds * 1_000_000)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Samples => "samples",
            Self::TenMinutes => "10m",
            Self::Hour => "1h",
            Self::Day => "24h",
        }
    }
}

#[derive(Clone, Copy)]
enum Prompt {
    Jump,
    Search,
}

enum Overlay {
    Panel(Panel, usize),
    Input(Prompt, String),
    Results {
        entries: Vec<Application>,
        selected: usize,
    },
}

struct Pin {
    application: Application,
    points: Vec<ApplicationPoint>,
    loaded: Option<(i64, i64)>,
}

impl Pin {
    fn slice(&self, first: i64, last: i64) -> &[ApplicationPoint] {
        let start = self.points.partition_point(|point| point.end_us < first);
        let end = self.points.partition_point(|point| point.end_us <= last);
        &self.points[start..end]
    }
}

struct Timeline {
    points: Vec<Point>,
    selected: usize,
    page_size: usize,
    window: Option<(i64, i64)>,
    latest_end: Option<i64>,
    live: bool,
    zoom: Zoom,
    automatic_axis: bool,
    by_process: bool,
    sort: SortOrder,
    focus: Focus,
    overview_sort: Option<SortOrder>,
    report: String,
    application_rows: Vec<DetailRow>,
    scroll: Option<usize>,
    overlay: Option<Overlay>,
    notice: String,
    pin: Option<Pin>,
}

impl Timeline {
    fn open(dir: &Path, page_size: usize) -> crate::Result<Self> {
        let mut timeline = Self {
            points: Vec::new(),
            selected: 0,
            page_size,
            window: None,
            latest_end: None,
            live: false,
            zoom: Zoom::Samples,
            automatic_axis: true,
            by_process: false,
            focus: Focus::Overview,
            overview_sort: None,
            sort: SortOrder {
                field: SortField::Cpu,
                ascending: false,
            },
            report: String::new(),
            application_rows: Vec::new(),
            scroll: None,
            overlay: None,
            notice: String::new(),
            pin: None,
        };
        timeline.latest(dir)?;
        Ok(timeline)
    }

    fn latest(&mut self, dir: &Path) -> crate::Result<()> {
        self.refresh_latest(dir, true, false).map(|_| ())
    }

    fn refresh_latest(
        &mut self,
        dir: &Path,
        force: bool,
        preserve_scroll: bool,
    ) -> crate::Result<bool> {
        let end = latest_end(dir)?;
        if end == self.latest_end && !force {
            return Ok(false);
        }
        let scroll = self.scroll;
        self.latest_end = end;
        if let Some(end) = end {
            self.load_ending(dir, end)?;
        } else {
            self.points.clear();
            self.window = None;
            self.selected = 0;
            self.refresh_pin(dir)?;
        }
        self.refresh_detail(dir)?;
        if preserve_scroll {
            self.scroll = scroll;
        }
        Ok(true)
    }

    fn poll_live(&mut self, dir: &Path) -> crate::Result<bool> {
        if !self.live || self.overlay.is_some() {
            return Ok(false);
        }
        self.refresh_latest(dir, false, true)
    }

    fn load_ending(&mut self, dir: &Path, through: i64) -> crate::Result<()> {
        self.window = self
            .zoom
            .duration()
            .map(|duration| (through - duration, through));
        self.points = match self.window {
            Some((after, through)) => history_window(dir, after, through)?,
            None => history(dir, through, self.page_size)?,
        };
        self.selected = self.points.len().saturating_sub(1);
        self.refresh_pin(dir)
    }

    fn refresh_pin(&mut self, dir: &Path) -> crate::Result<()> {
        if let (Some(pin), Some(first), Some(last)) =
            (&mut self.pin, self.points.first(), self.points.last())
        {
            let range = (first.end_us, last.end_us);
            if pin.loaded != Some(range) {
                pin.points = application_history(dir, &pin.application, range.0, range.1)?;
                pin.loaded = Some(range);
            }
        }
        Ok(())
    }

    fn refresh_detail(&mut self, dir: &Path) -> crate::Result<()> {
        let detail = match self.points.get(self.selected) {
            Some(point) => {
                let options = ReportOptions {
                    by_process: self.by_process,
                    sort: Some(self.sort),
                };
                detail_with_options(dir, point.end_us, options)?
            }
            None => crate::query::Detail {
                text: "No recorded history.".into(),
                rows: Vec::new(),
            },
        };
        self.report = detail.text;
        self.application_rows = detail.rows;
        self.scroll = None;
        Ok(())
    }

    fn older_page(&mut self, dir: &Path) -> crate::Result<bool> {
        let Some(first) = self.points.first() else {
            return Ok(false);
        };
        let before = self.window.map_or(first.end_us - 1, |(after, _)| after);
        let Some(previous) = history(dir, before, 1)?.pop() else {
            return Ok(false);
        };
        let through = match self.zoom.duration() {
            Some(duration) if previous.end_us > before - duration => before,
            _ => previous.end_us,
        };
        self.load_ending(dir, through)?;
        Ok(true)
    }

    fn newer_page(&mut self, dir: &Path) -> crate::Result<bool> {
        let (Some(last), Some(latest)) = (self.points.last(), self.latest_end) else {
            return Ok(false);
        };
        let after = self.window.map_or(last.end_us, |(_, through)| through);
        let (points, window) = if let Some(duration) = self.zoom.duration() {
            let through = (after + duration).min(latest);
            let points = history_window(dir, after, through)?;
            if points.is_empty() {
                let Some(next) = history_forward(dir, after, latest, 1)?.pop() else {
                    return Ok(false);
                };
                let after = next.end_us - 1;
                let through = (after + duration).min(latest);
                (history_window(dir, after, through)?, Some((after, through)))
            } else {
                (points, Some((after, through)))
            }
        } else {
            (history_forward(dir, after, latest, self.page_size)?, None)
        };
        if points.is_empty() {
            return Ok(false);
        }
        self.window = window;
        self.points = points;
        self.selected = 0;
        self.refresh_pin(dir)?;
        Ok(true)
    }

    fn ranges(&self, width: usize) -> Vec<Range<usize>> {
        if let Some((after, through)) = self.window {
            return bucket_ranges(&self.points, after, through, width);
        }
        let start = self
            .selected
            .saturating_sub(width / 2)
            .min(self.points.len().saturating_sub(width));
        (start..self.points.len().min(start + width))
            .map(|index| index..index + 1)
            .collect()
    }

    fn select_column(&mut self, key: Key) -> bool {
        let Some((after, through)) = self.window else {
            if key == Key::Older && self.selected > 0 {
                self.selected -= 1;
                return true;
            }
            if key == Key::Newer && self.selected + 1 < self.points.len() {
                self.selected += 1;
                return true;
            }
            return false;
        };
        let ranges = bucket_ranges(&self.points, after, through, self.page_size);
        let column = ranges.partition_point(|range| range.end <= self.selected);
        let target = if key == Key::Older {
            ranges[..column]
                .iter()
                .rev()
                .find(|range| !range.is_empty())
        } else {
            ranges
                .iter()
                .skip(column + 1)
                .find(|range| !range.is_empty())
        };
        if let Some(range) = target {
            self.selected = self.focus.busiest(&self.points, range.clone());
            return true;
        }
        false
    }

    fn editing(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Input(..)))
    }

    fn submit(&mut self, dir: &Path, prompt: Prompt, input: String) -> crate::Result<()> {
        self.notice.clear();
        match prompt {
            Prompt::Jump => {
                let selected = self.points.get(self.selected).map(|point| point.end_us);
                match jump_time(input.trim(), selected) {
                    Ok(at) => {
                        if let Some(end) = frame_at_or_nearest(dir, at)? {
                            self.latest_end = self.latest_end.max(Some(end));
                            self.load_ending(dir, end)?;
                            if let Some(point) = self.points.get(self.selected)
                                && !(point.start_us < at && at <= point.end_us
                                    || point.start_us == at && at == point.end_us)
                            {
                                self.notice =
                                    "No interval at that time. Showing the nearest record.".into();
                            }
                            self.refresh_detail(dir)?;
                        } else {
                            self.notice = "No recorded history.".into();
                        }
                    }
                    Err(error) => {
                        self.notice = format!("Invalid time. {error}");
                        self.overlay = Some(Overlay::Input(prompt, input));
                    }
                }
            }
            Prompt::Search => {
                let entries = match self.points.get(self.selected) {
                    Some(point) => search_applications(dir, point.end_us, input.trim())?,
                    None => Vec::new(),
                };
                if entries.is_empty() {
                    self.notice = "No matching applications in this interval.".into();
                    self.overlay = Some(Overlay::Input(prompt, input));
                } else {
                    self.overlay = Some(Overlay::Results {
                        entries,
                        selected: 0,
                    });
                }
            }
        }
        Ok(())
    }

    fn update_overlay(
        &mut self,
        dir: &Path,
        overlay: Overlay,
        key: Key,
        height: usize,
    ) -> crate::Result<()> {
        match overlay {
            Overlay::Panel(panel, mut cursor) => {
                let last = match panel {
                    Panel::Help => panels::max_help_scroll(height),
                    _ => self.application_rows.len().saturating_sub(1),
                };
                let next = match (panel, key) {
                    (Panel::Detail, Key::Cancel) => Panel::Rows,
                    (_, Key::Cancel) | (Panel::Help, Key::Help) => return Ok(()),
                    (Panel::Rows, Key::Enter) => Panel::Detail,
                    (Panel::Detail, _) => panel,
                    (_, Key::DetailsUp) => {
                        cursor = cursor.min(last).saturating_sub(1);
                        panel
                    }
                    (_, Key::DetailsDown) => {
                        cursor = (cursor + 1).min(last);
                        panel
                    }
                    _ => panel,
                };
                self.overlay = Some(Overlay::Panel(next, cursor));
            }
            _ if key == Key::Cancel => self.notice.clear(),
            Overlay::Input(prompt, input) if key == Key::Enter => {
                self.submit(dir, prompt, input)?
            }
            Overlay::Input(prompt, mut input) => {
                match key {
                    Key::Text(character) if !character.is_control() && input.len() < 1024 => {
                        input.push(character);
                        self.notice.clear();
                    }
                    Key::Backspace => {
                        input.pop();
                        self.notice.clear();
                    }
                    _ => {}
                }
                self.overlay = Some(Overlay::Input(prompt, input));
            }
            Overlay::Results { entries, selected } if key == Key::Enter => {
                self.pin = Some(Pin {
                    application: entries[selected].clone(),
                    points: Vec::new(),
                    loaded: None,
                });
                self.refresh_pin(dir)?;
                self.scroll = None;
            }
            Overlay::Results {
                entries,
                mut selected,
            } => {
                match key {
                    Key::DetailsUp => selected = selected.saturating_sub(1),
                    Key::DetailsDown => selected = (selected + 1).min(entries.len() - 1),
                    _ => {}
                }
                self.overlay = Some(Overlay::Results { entries, selected });
            }
        }
        Ok(())
    }

    fn update(&mut self, dir: &Path, key: Key, height: usize) -> crate::Result<bool> {
        if let Some(overlay) = self.overlay.take() {
            self.update_overlay(dir, overlay, key, height)?;
            return Ok(true);
        }
        self.notice.clear();
        let pauses_live = matches!(
            key,
            Key::Older
                | Key::Newer
                | Key::PageOlder
                | Key::PageNewer
                | Key::First
                | Key::Jump
                | Key::Search
        );
        let stopped_live = pauses_live && self.live;
        if pauses_live {
            self.live = false;
        }
        match key {
            Key::Help => {
                self.overlay = Some(Overlay::Panel(Panel::Help, 0));
                return Ok(true);
            }
            Key::Enter => {
                if self.application_rows.is_empty() {
                    self.notice = "No rows in this interval".into();
                } else {
                    self.overlay = Some(Overlay::Panel(Panel::Rows, 0));
                }
                return Ok(true);
            }
            Key::Focus(index) => {
                let focus = match index {
                    1 => Focus::Cpu,
                    2 => Focus::Ram,
                    3 => Focus::Disk,
                    4 => Focus::Network,
                    _ => Focus::Overview,
                };
                if focus == self.focus {
                    return Ok(false);
                }
                if self.focus == Focus::Overview {
                    self.overview_sort = Some(self.sort);
                }
                self.focus = focus;
                self.sort = match focus {
                    Focus::Overview => self.overview_sort.take().unwrap_or(self.sort),
                    Focus::Cpu | Focus::Ram => SortOrder {
                        field: if focus == Focus::Cpu {
                            SortField::Cpu
                        } else {
                            SortField::Ram
                        },
                        ascending: false,
                    },
                    _ => self.overview_sort.unwrap_or(self.sort),
                };
            }
            Key::NextPeak | Key::PrevPeak => {
                let forward = key == Key::NextPeak;
                let Some(index) = self.focus.peak(&self.points, self.selected, forward) else {
                    self.notice = format!(
                        "No {} peak in this window",
                        if forward { "next" } else { "previous" }
                    );
                    return Ok(true);
                };
                self.live = false;
                self.selected = index;
            }
            Key::Older | Key::Newer if self.select_column(key) => {}
            Key::Older | Key::PageOlder => {
                if !self.older_page(dir)? {
                    return Ok(stopped_live);
                }
            }
            Key::Newer | Key::PageNewer => {
                if !self.newer_page(dir)? {
                    return Ok(stopped_live);
                }
            }
            Key::First => self.selected = 0,
            Key::Latest => {
                self.latest(dir)?;
                return Ok(true);
            }
            Key::Live => {
                self.live = !self.live;
                if self.live {
                    self.refresh_latest(dir, true, false)?;
                }
                return Ok(true);
            }
            Key::ZoomIn | Key::ZoomOut => {
                let Some(zoom) = self.zoom.step(key) else {
                    return Ok(false);
                };
                self.zoom = zoom;
                if let Some(point) = self.points.get(self.selected) {
                    self.load_ending(dir, point.end_us)?;
                }
            }
            Key::Jump | Key::Search => {
                let prompt = if key == Key::Jump {
                    Prompt::Jump
                } else {
                    Prompt::Search
                };
                self.overlay = Some(Overlay::Input(prompt, String::new()));
                return Ok(true);
            }
            Key::Unpin => {
                self.pin = None;
                self.scroll = None;
                return Ok(true);
            }
            Key::Axis => {
                self.automatic_axis = !self.automatic_axis;
                return Ok(true);
            }
            Key::Processes => self.by_process = !self.by_process,
            Key::SortField => {
                let field = match self.sort.field {
                    SortField::Cpu => SortField::Ram,
                    SortField::Ram => SortField::DiskRead,
                    SortField::DiskRead => SortField::DiskWrite,
                    SortField::DiskWrite => SortField::Name,
                    SortField::Name => SortField::Cpu,
                };
                self.sort = SortOrder {
                    field,
                    ascending: matches!(field, SortField::Name),
                };
            }
            Key::ReverseSort => self.sort.ascending = !self.sort.ascending,
            Key::DetailsUp => {
                self.scroll = match self.report_offset() {
                    Some(0) if self.focus == Focus::Network => Some(0),
                    offset => offset.and_then(|row| row.checked_sub(1)),
                };
                return Ok(true);
            }
            Key::DetailsDown => {
                let last = self
                    .report
                    .lines()
                    .count()
                    .saturating_sub(self.detail_capacity(height));
                let current = self.report_offset();
                self.scroll = Some(
                    current
                        .map_or(0, |row| row + 1)
                        .min(last.max(current.unwrap_or(0))),
                );
                return Ok(true);
            }
            Key::Overview => {
                self.scroll = None;
                return Ok(true);
            }
            _ => return Ok(false),
        }
        self.refresh_detail(dir)?;
        Ok(true)
    }

    fn report_offset(&self) -> Option<usize> {
        if self.focus == Focus::Network && self.scroll.is_none() {
            return self.report.lines().position(|line| line == "Interfaces");
        }
        self.scroll
    }

    fn plot_pin(&self, height: usize) -> bool {
        self.pin.is_some() && !self.points.is_empty() && height >= 16
    }

    fn pin_rows(&self, height: usize) -> usize {
        if self.plot_pin(height) {
            4
        } else {
            usize::from(self.pin.is_some())
        }
    }

    fn plot_rows(&self, height: usize) -> usize {
        match self.focus {
            Focus::Overview if height < 18 => 0,
            Focus::Overview => (height.saturating_sub(14) / 5).clamp(1, 5),
            Focus::Cpu | Focus::Ram => (height / 3).clamp(2, 15),
            Focus::Disk | Focus::Network => (height / 6).clamp(1, 8),
        }
    }

    fn detail_capacity(&self, height: usize) -> usize {
        if self.overlay.is_some() {
            return height.saturating_sub(4);
        }
        let rows = self.plot_rows(height);
        let graph_rows = if self.points.is_empty() {
            0
        } else {
            // Time range and selection marker surround the visible charts.
            2 + match self.focus {
                Focus::Overview if rows == 0 => 6,
                Focus::Overview => 6 + 2 * rows,
                Focus::Cpu | Focus::Ram => 1 + rows,
                Focus::Network | Focus::Disk => 2 + 2 * rows,
            }
        };
        height.saturating_sub(3 + graph_rows + self.pin_rows(height))
    }

    fn lines(&self, (width, height): (usize, usize)) -> Vec<String> {
        if let Some(Overlay::Panel(panel, cursor)) = &self.overlay {
            return panels::lines(
                *panel,
                &self.application_rows,
                self.by_process,
                *cursor,
                (width, height),
            );
        }
        let mode = if self.by_process {
            "Processes"
        } else {
            "Applications"
        };
        let field = match self.sort.field {
            SortField::Cpu => "CPU",
            SortField::Ram => "RAM",
            SortField::DiskRead => "DiskRead",
            SortField::DiskWrite => "DiskWrite",
            SortField::Name => "Name",
        };
        let direction = if self.sort.ascending { '↑' } else { '↓' };
        let zoom = self.zoom.label();
        let live = if self.live {
            "\x1b[1;32m● LIVE"
        } else {
            "\x1b[33mⅡ PAUSED"
        };
        let focus = self.focus.label();
        let mut header = format!("\x1b[1;36m Heatlog\x1b[0m  {live}\x1b[0m  {focus}");
        if width >= 70 {
            header.push_str(&format!(
                "  \x1b[2m│\x1b[0m  {mode}  {field}{direction}  ·  {zoom}"
            ));
        } else if width >= 48 {
            header.push_str(&format!("  {field}{direction}  {zoom}"));
        }
        let mut lines = vec![header];
        if height < 9 || width <= LABEL_WIDTH {
            lines.push("Enlarge the terminal to view history. q quit".into());
            return lines;
        }

        if self.overlay.is_none() {
            self.history_lines(width, height, &mut lines);
        }
        if self.notice.is_empty() {
            lines.push(format!("\x1b[2m{}\x1b[0m", "─".repeat(width)));
        } else {
            lines.push(fit_display(&clean_line(&self.notice), width));
        }

        let available = self.detail_capacity(height);
        let help = match &self.overlay {
            Some(Overlay::Panel(..)) => unreachable!(),
            Some(Overlay::Input(prompt, input)) => {
                let label = match prompt {
                    Prompt::Jump if width < 55 => "Go to time: ",
                    Prompt::Search if width < 55 => "Find app: ",
                    Prompt::Jump => "Go to time (HH:MM or YYYY-MM-DD HH:MM): ",
                    Prompt::Search => "Find applications in this interval: ",
                };
                let suffix_width = width.saturating_sub(label.chars().count() + 2);
                let offset = input.chars().count().saturating_sub(suffix_width);
                let suffix: String = input.chars().skip(offset).collect();
                lines.push(format!("{label}{suffix}▏"));
                " Enter confirm   Esc cancel"
            }
            Some(Overlay::Results { entries, selected }) => {
                lines.push(format!(
                    " Matching applications ({}/{})",
                    selected + 1,
                    entries.len()
                ));
                let capacity = available.saturating_sub(1);
                let start = selected.saturating_sub(capacity.saturating_sub(1));
                lines.extend(entries.iter().enumerate().skip(start).take(capacity).map(
                    |(index, app)| {
                        let pointer = if index == *selected { "›" } else { " " };
                        format!(" {pointer} {}", clean_line(&app.label))
                    },
                ));
                " ↑/↓ select   Enter pin   Esc cancel"
            }
            None => {
                let scroll = self.report_offset();
                lines.extend(report_lines(
                    &self.report,
                    &self.application_rows,
                    self.by_process,
                    available,
                    scroll,
                    width,
                ));
                if width >= 79 {
                    " 0–4 focus  n/N peak  Enter rows  / find  Space live  +/- zoom  ? help  q quit"
                } else if width >= 51 {
                    " 0–4 focus  n/N peak  Enter rows  ? help  q quit"
                } else {
                    " ? help  q quit"
                }
            }
        };
        if self.overlay.is_some() {
            lines.resize(height - 2, String::new());
            lines.push(
                self.points
                    .get(self.selected)
                    .map_or_else(String::new, |point| {
                        format!(" Selected date: {}", clock(point.end_us, "%Y-%m-%d"))
                    }),
            );
        }
        lines.resize(height - 1, String::new());
        lines.push(format!("\x1b[36m{help}\x1b[0m"));
        lines
    }

    fn history_lines(&self, width: usize, height: usize, lines: &mut Vec<String>) {
        let chart_width = width.saturating_sub(LABEL_WIDTH + 12).max(1);
        let ranges = self.ranges(chart_width);
        let column = ranges
            .iter()
            .position(|range| range.contains(&self.selected))
            .unwrap_or(0);
        if !self.points.is_empty() {
            let (from, through) = self.window.unwrap_or_else(|| {
                let first = ranges.first().unwrap().start;
                let last = ranges.last().unwrap().end - 1;
                (self.points[first].start_us, self.points[last].end_us)
            });
            let chosen = &self.points[self.selected];
            let interface = chosen
                .net_interface
                .as_deref()
                .map(clean_line)
                .unwrap_or_default();
            let temp = chosen
                .cpu_temp_c
                .map_or_else(|| "—".into(), |c| format!("{c:.0}°C"));
            let period = if self.window.is_some() {
                " · peaks"
            } else {
                ""
            };
            let pattern = if width < 62 {
                "%H:%M:%S"
            } else {
                "%b %d %H:%M:%S"
            };
            lines.push(fit_display(
                &format!(
                    " {} – {}{period} · Temp {temp}{}",
                    clock(from, pattern),
                    clock(through, pattern),
                    if interface.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", interface)
                    },
                ),
                width,
            ));
            let rows = self.plot_rows(height);
            for (group, name, color, metric) in [
                (
                    Focus::Cpu,
                    "CPU %",
                    "\x1b[38;5;75m",
                    (|point: &Point| point.cpu) as fn(&Point) -> Option<f64>,
                ),
                (Focus::Ram, "RAM %", "\x1b[38;5;114m", |point: &Point| {
                    point.ram
                }),
            ] {
                if self.focus != Focus::Overview && self.focus != group {
                    continue;
                }
                let values = ranges.iter().map(|range| {
                    self.points[range.clone()]
                        .iter()
                        .filter_map(metric)
                        .reduce(f64::max)
                });
                if rows == 0 {
                    let graph = sparkline(&format!(" {name} "), color, values, Some(column), true);
                    let reading = format_value(metric(chosen), "%");
                    lines.push(format!("{graph} {reading:>11}"));
                } else {
                    lines.extend(percent_chart(
                        name,
                        color,
                        &values.collect::<Vec<_>>(),
                        (column, metric(chosen)),
                        rows,
                        self.automatic_axis,
                    ));
                }
            }
            for (group, name, color, metric) in [
                (
                    Focus::Network,
                    "RX",
                    "\x1b[38;5;39m",
                    (|p: &Point| p.net_rx_bytes_per_sec) as fn(&Point) -> Option<f64>,
                ),
                (Focus::Network, "TX", "\x1b[38;5;45m", |p: &Point| {
                    p.net_tx_bytes_per_sec
                }),
                (Focus::Disk, "Read", "\x1b[38;5;135m", |p: &Point| {
                    p.disk_read_bytes_per_sec
                }),
                (Focus::Disk, "Write", "\x1b[38;5;214m", |p: &Point| {
                    p.disk_write_bytes_per_sec
                }),
            ] {
                if self.focus != Focus::Overview && self.focus != group {
                    continue;
                }
                let values: Vec<_> = ranges
                    .iter()
                    .map(|range| {
                        self.points[range.clone()]
                            .iter()
                            .filter_map(metric)
                            .reduce(f64::max)
                    })
                    .collect();
                if self.focus == Focus::Overview {
                    lines.push(rate_chart(name, color, &values, (column, metric(chosen))));
                } else {
                    lines.extend(chart::rate_plot(
                        name,
                        color,
                        &values,
                        (column, metric(chosen)),
                        rows,
                    ));
                }
            }
            let marker = format!("       {}\x1b[1;36m▲\x1b[0m", " ".repeat(column));
            let time = clock(chosen.end_us, "%H:%M:%S");
            lines.push(format!(
                "{marker}{time:>pad$}",
                pad = width.saturating_sub(LABEL_WIDTH + column + 1)
            ));
        }
        if let Some(pin) = &self.pin {
            lines.push(format!(" Pinned: {}", clean_line(&pin.application.label)));
            if self.plot_pin(height) {
                self.pin_lines(pin, &ranges, column, lines);
            }
        }
    }

    fn pin_lines(
        &self,
        pin: &Pin,
        ranges: &[Range<usize>],
        column: usize,
        lines: &mut Vec<String>,
    ) {
        let (cpu, ram): (Vec<_>, Vec<_>) = ranges
            .iter()
            .map(|range| {
                let values = if range.is_empty() {
                    &[][..]
                } else {
                    pin.slice(
                        self.points[range.start].end_us,
                        self.points[range.end - 1].end_us,
                    )
                };
                (
                    values.iter().filter_map(|point| point.cpu).reduce(f64::max),
                    values.iter().filter_map(|point| point.ram).reduce(f64::max),
                )
            })
            .unzip();
        let scale = |values: &[Option<f64>]| {
            values
                .iter()
                .flatten()
                .copied()
                .reduce(f64::max)
                .filter(|&max| max > 0.0)
                .map_or(1.0, |max| max.max(0.001))
        };
        let cpu_scale = scale(&cpu);
        let ram_scale = scale(&ram);
        lines.push(sparkline(
            " P CPU ",
            "\x1b[38;5;75m",
            cpu.into_iter()
                .map(|value| value.map(|pct| pct * 100.0 / cpu_scale)),
            Some(column),
            false,
        ));
        lines.push(sparkline(
            " P RAM ",
            "\x1b[38;5;114m",
            ram.into_iter()
                .map(|value| value.map(|pct| pct * 100.0 / ram_scale)),
            Some(column),
            false,
        ));
        let selected = self.points[self.selected].end_us;
        let selected = pin.slice(selected, selected).last();
        let current_cpu = format_value(selected.and_then(|point| point.cpu), "pp");
        let current_ram = match selected.and_then(|point| point.ram_bytes) {
            Some(bytes) => {
                let mb = bytes as f64 / 1_000_000.0;
                match selected.and_then(|point| point.ram) {
                    Some(percent) => format!("{mb:.2} MB ({percent:.2} %)"),
                    None => format!("{mb:.2} MB"),
                }
            }
            None => "—".into(),
        };
        lines.push(format!(" P CPU {current_cpu} (scale {cpu_scale:.3} pp)   P RAM {current_ram} (scale {ram_scale:.3}%)"));
    }
}

fn format_value(value: Option<f64>, unit: &str) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.2} {unit}"))
}

fn jump_time(text: &str, selected: Option<i64>) -> crate::Result<i64> {
    if let Ok(time) = NaiveTime::parse_from_str(text, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(text, "%H:%M"))
    {
        let day = selected
            .and_then(DateTime::<Utc>::from_timestamp_micros)
            .map_or_else(
                || Local::now().date_naive(),
                |time| time.with_timezone(&Local).date_naive(),
            );
        return crate::local_time(&format!("{}", day.and_time(time)));
    }
    if let Ok(time) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M") {
        return crate::local_time(&time.to_string());
    }
    crate::local_time(text)
}

fn clean_line(line: &str) -> String {
    line.chars()
        .map(|char| if char.is_control() { ' ' } else { char })
        .collect()
}

fn clock(at_us: i64, pattern: &str) -> String {
    DateTime::<Utc>::from_timestamp_micros(at_us)
        .map(|utc| utc.with_timezone(&Local).format(pattern).to_string())
        .unwrap_or_else(|| at_us.to_string())
}

fn sparkline(
    label: &str,
    color: &str,
    points: impl Iterator<Item = Option<f64>>,
    selected_column: Option<usize>,
    absolute_usage: bool,
) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let mut line = String::from(label);
    line.push_str(color);
    let mut active = color;
    for (column, point) in points.enumerate() {
        let glyph = match point {
            Some(percent) => BARS[(percent.clamp(0.0, 100.0) * 0.07).round() as usize],
            None => '·',
        };
        let base = if absolute_usage {
            chart::usage_color(point, color)
        } else {
            color
        };
        if active != base {
            line.push_str(base);
            active = base;
        }
        if selected_column == Some(column) {
            line.push_str(SELECTED_COLOR);
            line.push(glyph);
            line.push_str(base);
        } else {
            line.push(glyph);
        }
    }
    line.push_str("\x1b[0m");
    line
}

fn report_lines(
    report: &str,
    rows: &[DetailRow],
    by_process: bool,
    available: usize,
    scroll: Option<usize>,
    width: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = report.lines().map(str::to_owned).collect();
    let apps = lines
        .iter()
        .position(|line| line.starts_with("Applications") || line.starts_with("Processes"));
    let mut table_heading = None;
    if let Some(apps) = apps {
        let app_end = lines[apps + 1..]
            .iter()
            .position(|line| line.starts_with("Unattributed CPU"))
            .map_or(lines.len(), |offset| apps + 1 + offset);
        let visible = if scroll.is_none() {
            rows.len().min(available)
        } else {
            rows.len()
        };
        let app_table = app_table_lines(&rows[..visible], by_process, width);
        table_heading = Some(apps);
        lines.splice(apps..app_end, app_table);
    }

    if scroll.is_none()
        && let Some(interface) = lines.iter().position(|line| line.starts_with("Interfaces"))
        && let Some(apps) = table_heading
    {
        // The charts already show CPU, RAM, disk activity and temperature.
        // Keep the interval, CPU/RAM summary, PSI, busiest interface and
        // ranked app rows in the small overview. Scrolling exposes every
        // line of the full report.
        let mut overview: Vec<String> = Vec::with_capacity(available);
        if let Some(interval) = lines.first() {
            overview.push(interval.clone());
        }
        if let Some(summary) = lines.iter().find(|line| line.starts_with("CPU ")) {
            overview.push(
                summary
                    .replace(" (interval average)", "")
                    .replace(" (some counters or identities unavailable)", ""),
            );
        }
        if available >= 8
            && let Some(psi) = lines.iter().find(|line| line.starts_with("Memory PSI"))
        {
            overview.push(psi.clone());
        }
        if available >= 6
            && let Some(row) = lines[interface + 1..apps]
                .iter()
                .find(|line| line.starts_with("  "))
        {
            overview.push(format!("Net  {}", row.trim_start()));
        }
        overview.extend(
            lines[apps..]
                .iter()
                .take(1 + rows.len())
                .take(available.saturating_sub(overview.len()))
                .cloned(),
        );
        lines = overview;
    }

    lines
        .into_iter()
        .skip(scroll.unwrap_or_default())
        .take(available)
        .map(|line| {
            let clean = clean_line(&line);
            let clean = format_metric_unknowns(&clean);
            let clean = fit_display(&clean, width);
            if line.starts_with("Interfaces")
                || clean.trim_start().starts_with("CPU pp")
                || ["Applications", "Processes"]
                    .iter()
                    .any(|heading| clean.starts_with(heading))
            {
                format!("\x1b[1;36m{clean}\x1b[0m")
            } else {
                clean
            }
        })
        .collect()
}

fn app_table_lines(rows: &[DetailRow], by_process: bool, width: usize) -> Vec<String> {
    let narrow = width < 48;
    let cpu_width = if narrow {
        6.min(width / 5)
    } else {
        8.min(width)
    };
    let ram_width = if narrow {
        6.min(width / 5)
    } else {
        10.min(width)
    };
    let min_name_width = if width >= 36 { 8 } else { 2 };
    let rate_width =
        (width.saturating_sub(cpu_width + ram_width + min_name_width + 4) / 2).clamp(4, 13);
    let name_width = width.saturating_sub(cpu_width + ram_width + rate_width * 2 + 4);
    let has_partial = rows
        .iter()
        .any(|row| row.cpu_partial || row.read_partial || row.write_partial);
    let name_header = match (by_process, has_partial, name_width) {
        (true, true, width) if width >= 16 => "Process *partial",
        (false, true, width) if width >= 19 => "Application *partial",
        (true, _, width) if width >= 7 => "Process",
        (false, _, width) if width >= 11 => "Application",
        (true, _, _) => "Proc",
        _ => "App",
    };
    let heading = format!(
        "{} {} {} {} {}",
        pad_left(if cpu_width < 6 { "CPU" } else { "CPU pp" }, cpu_width),
        pad_left("RAM", ram_width),
        pad_right(name_header, name_width),
        pad_left("Read", rate_width),
        pad_left("Write", rate_width),
    );
    let mut result = vec![heading];
    result.extend(rows.iter().map(|row| {
        let cpu = row.cpu_percent_points.map_or_else(
            || "—".into(),
            |value| {
                if cpu_width < 6 {
                    format!("{value:.0}")
                } else {
                    format!("{value:.2}")
                }
            },
        );
        let cpu = if row.cpu_partial {
            format!("{cpu}*")
        } else {
            cpu
        };
        let ram = format_size(row.ram_bytes, ram_width);
        let name = fit_name(&row.name, name_width, by_process);
        let read = format_rate_cell(row.disk_read_bytes_per_sec, row.read_partial, rate_width);
        let write = format_rate_cell(row.disk_write_bytes_per_sec, row.write_partial, rate_width);
        format!(
            "{} {} {} {} {}",
            pad_left(&cpu, cpu_width),
            pad_left(&ram, ram_width),
            pad_right(&name, name_width),
            pad_left(&read, rate_width),
            pad_left(&write, rate_width),
        )
    }));
    result
}

fn format_rate_cell(rate: Option<f64>, partial: bool, width: usize) -> String {
    let Some(rate) = rate else {
        return "—".into();
    };
    let full = format!(
        "{}{}",
        chart::format_rate(rate),
        if partial { "*" } else { "" }
    );
    if UnicodeWidthStr::width(full.as_str()) <= width {
        return full;
    }
    let units = ["B/s", "K/s", "M/s", "G/s", "T/s"];
    let mut scaled = rate.max(0.0);
    let mut unit = 0;
    while scaled >= 1024.0 && unit + 1 < units.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    let suffix = if partial { "*" } else { "" };
    for precision in [1, 0] {
        let value = if precision == 1 {
            format!("{scaled:.1}{}{}", units[unit], suffix)
        } else {
            format!("{scaled:.0}{}{}", units[unit], suffix)
        };
        if UnicodeWidthStr::width(value.as_str()) <= width {
            return value;
        }
    }
    "—".into()
}

fn format_size(bytes: i64, width: usize) -> String {
    let mut value = bytes.max(0) as f64;
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    let full = if unit == 0 {
        format!("{value:.0} B")
    } else {
        format!("{value:.1} {}", units[unit])
    };
    if UnicodeWidthStr::width(full.as_str()) <= width {
        return full;
    }
    let compact_units = ["B", "K", "M", "G", "T"];
    for precision in [1, 0] {
        let compact = if precision == 1 {
            format!("{value:.1}{}", compact_units[unit])
        } else {
            format!("{value:.0}{}", compact_units[unit])
        };
        if UnicodeWidthStr::width(compact.as_str()) <= width {
            return compact;
        }
    }
    "—".into()
}

fn fit_name(name: &str, width: usize, by_process: bool) -> String {
    if by_process && let Some(rest) = name.strip_prefix("PID ") {
        if UnicodeWidthStr::width(name) <= width {
            return name.to_owned();
        }
        let (pid, rest) = rest.split_once("  ").unwrap_or((rest, ""));
        let mut pieces = rest.splitn(2, "  ");
        let process_name = pieces.next().unwrap_or("");
        let executable = pieces.next().unwrap_or("");
        let executable = executable
            .rsplit('/')
            .next()
            .filter(|part| !part.is_empty())
            .unwrap_or(executable);
        if process_name == executable {
            let deduped = format!("PID {pid} {process_name}");
            return clip_display(&deduped, width, false);
        }
        let shortened = format!("PID {pid} {process_name} {executable}");
        return clip_display(&shortened, width, false);
    }
    let app_name = if name.starts_with('/') {
        name.rsplit('/').next().unwrap_or(name)
    } else {
        name
    };
    if UnicodeWidthStr::width(app_name) <= width {
        app_name.to_owned()
    } else {
        clip_display(app_name, width, true)
    }
}

fn format_metric_unknowns(line: &str) -> String {
    if line.starts_with("Disk ") {
        return line
            .replace("Read unknown", "Read —")
            .replace("Write unknown", "Write —");
    }
    if line.starts_with("Memory PSI") {
        return line
            .replace("Some unknown", "Some —")
            .replace("Full unknown", "Full —");
    }
    if line.starts_with("CPU temperature") {
        return line.replace("unknown", "—");
    }
    if line.starts_with("CPU ") && line.contains(" RAM ") {
        return line.replace("unknown", "—");
    }
    if let Some((prefix, rest)) = line.split_once("  RX ")
        && let Some((rx, tx)) = rest.split_once("  TX ")
    {
        return format!(
            "{prefix}  RX {}  TX {}",
            if rx == "unknown" { "—" } else { rx },
            if tx == "unknown" { "—" } else { tx },
        );
    }
    line.to_owned()
}

fn pad_left(value: &str, width: usize) -> String {
    let value = clip_display(value, width, true);
    format!(
        "{}{}",
        " ".repeat(width.saturating_sub(UnicodeWidthStr::width(value.as_str()))),
        value
    )
}

fn pad_right(value: &str, width: usize) -> String {
    let value = clip_display(value, width, false);
    format!(
        "{}{}",
        value,
        " ".repeat(width.saturating_sub(UnicodeWidthStr::width(value.as_str())))
    )
}

fn fit_display(value: &str, width: usize) -> String {
    clip_display(value, width, false)
}

fn clip_display(value: &str, width: usize, keep_tail: bool) -> String {
    if UnicodeWidthStr::width(value) <= width {
        return value.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let ellipsis = if width >= 2 { "…" } else { "" };
    let budget = width.saturating_sub(UnicodeWidthStr::width(ellipsis));
    let chars: Vec<_> = value.chars().collect();
    let iter: Box<dyn Iterator<Item = char>> = if keep_tail {
        Box::new(chars.into_iter().rev())
    } else {
        Box::new(chars.into_iter())
    };
    let mut selected = Vec::new();
    let mut used = 0;
    for ch in iter {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + char_width > budget {
            break;
        }
        used += char_width;
        selected.push(ch);
    }
    if keep_tail {
        selected.reverse();
        format!("{ellipsis}{}", selected.into_iter().collect::<String>())
    } else {
        format!("{}{ellipsis}", selected.into_iter().collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail_row(name: &str, read: Option<f64>, write: Option<f64>) -> DetailRow {
        DetailRow {
            cpu_percent_points: Some(70.0),
            cpu_partial: false,
            ram_bytes: 50 * 1024 * 1024,
            name: name.to_owned(),
            disk_read_bytes_per_sec: read,
            disk_write_bytes_per_sec: write,
            read_partial: false,
            write_partial: false,
        }
    }

    #[test]
    fn detail_table_orders_identity_before_right_aligned_disk_columns() {
        let rows = [detail_row("/opt/a/worker", Some(0.0), None)];
        let table = app_table_lines(&rows, false, 80);
        assert_eq!(table.len(), 2);
        assert!(table[0].contains("CPU pp"));
        assert!(table[0].contains("RAM"));
        assert!(table[0].contains("Application"));
        assert!(table[0].contains("Read"));
        assert!(table[0].contains("Write"));
        assert!(table[1].contains("worker"));
        assert!(table[1].contains("0 B/s"));
        assert!(table[1].ends_with('—'));
        assert_eq!(UnicodeWidthStr::width(table[0].as_str()), 80);
        assert_eq!(UnicodeWidthStr::width(table[1].as_str()), 80);
    }

    #[test]
    fn process_rows_keep_pid_at_front_and_partial_markers() {
        let mut row = detail_row(
            "PID 482  worker  /usr/bin/worker",
            Some(123.4 * 1024.0 * 1024.0),
            Some(0.0),
        );
        row.cpu_partial = true;
        row.read_partial = true;
        let line = app_table_lines(&[row], true, 80).remove(1);
        assert!(line.contains("PID 482"));
        assert!(line.contains("worker"));
        assert!(line.contains("123.4 MiB/s*"));
        assert!(line.ends_with("0 B/s"));
    }

    #[test]
    fn app_names_use_basename_and_unicode_clips_by_terminal_cells() {
        assert_eq!(fit_name("/usr/bin/short", 40, false), "short");
        let app = fit_name("/opt/very/long/界面-monitor-process", 12, false);
        assert!(app.ends_with("monitor-process") || app.ends_with("process"));
        assert!(UnicodeWidthStr::width(app.as_str()) <= 12);
        let process = fit_name("PID 482  worker  /usr/bin/very-long-worker", 13, true);
        assert!(process.starts_with("PID 482"));
        assert!(UnicodeWidthStr::width(process.as_str()) <= 13);
    }

    #[test]
    fn unknown_metrics_are_replaced_without_rewriting_names() {
        assert_eq!(
            format_metric_unknowns("Disk   Read unknown  Write 0 B/s"),
            "Disk   Read —  Write 0 B/s"
        );
        assert_eq!(
            format_metric_unknowns("  unknown-app  RX unknown  TX 0 B/s"),
            "  unknown-app  RX —  TX 0 B/s"
        );
        assert_eq!(
            format_metric_unknowns("CPU temperature   unknown"),
            "CPU temperature   —"
        );
    }

    #[test]
    fn table_rows_fit_narrow_and_wide_unicode_terminals() {
        let rows = [detail_row(
            "应用程序-long-name",
            Some(123.4 * 1024.0 * 1024.0),
            Some(0.0),
        )];
        for width in [24, 40, 80, 120] {
            for line in app_table_lines(&rows, false, width) {
                assert!(
                    UnicodeWidthStr::width(line.as_str()) <= width,
                    "{width}: {line}"
                );
            }
        }
    }

    #[test]
    fn jump_uses_the_selected_local_day_for_a_time_without_date() {
        let selected = crate::local_time("2026-12-09 16:30:00").unwrap();
        assert_eq!(
            jump_time("14:30", Some(selected)).unwrap(),
            crate::local_time("2026-12-09 14:30:00").unwrap(),
        );
        assert_eq!(
            jump_time("2026-12-10 14:30", Some(selected)).unwrap(),
            crate::local_time("2026-12-10 14:30:00").unwrap(),
        );
        assert_eq!(
            jump_time("2026-12-10T14:30:00+03:00", Some(selected)).unwrap(),
            crate::local_time("2026-12-10T11:30:00Z").unwrap(),
        );
        assert!(jump_time("25:70", Some(selected)).is_err());
    }

    #[test]
    fn input_decodes_normal_and_application_keys_across_reads() {
        let mut input = Input::default();
        let first: Vec<_> = b"\x1b[D\x1bO"
            .iter()
            .filter_map(|&byte| input.decode(byte, false))
            .collect();
        let next: Vec<_> = b"C\x1b[5~\x1b[6~\x1b[4~\x1b[Apsr\x03"
            .iter()
            .filter_map(|&byte| input.decode(byte, false))
            .collect();
        assert_eq!(first, [Key::Older]);
        assert_eq!(
            next,
            [
                Key::Newer,
                Key::PageOlder,
                Key::PageNewer,
                Key::Latest,
                Key::DetailsUp,
                Key::Processes,
                Key::SortField,
                Key::ReverseSort,
                Key::Quit,
            ]
        );
    }

    #[test]
    fn plots_preserve_gaps_and_percent_extremes() {
        assert_eq!(
            sparkline(
                "CPU ",
                "",
                [Some(0.0), None, Some(100.0)].into_iter(),
                None,
                false
            ),
            "CPU ▁·█\x1b[0m"
        );
    }

    #[test]
    fn sparkline_highlights_the_selected_column_even_when_the_app_has_no_value() {
        let points = [Some(0.0), None, Some(100.0)];
        let color = "\x1b[38;5;75m";
        assert_eq!(
            sparkline(" P CPU ", color, points.into_iter(), Some(0), false),
            format!(" P CPU {color}{SELECTED_COLOR}▁{color}·█\x1b[0m")
        );
        assert_eq!(
            sparkline(" P CPU ", color, points.into_iter(), Some(1), false),
            format!(" P CPU {color}▁{SELECTED_COLOR}·{color}█\x1b[0m")
        );
    }

    #[test]
    fn overview_shows_both_panels_and_details_keep_all_interfaces() {
        let report = format!(
            "interval\nCPU and RAM\nInterfaces\n{}Applications\n  cargo\n",
            (0..12)
                .map(|index| format!("  iface{index}\n"))
                .collect::<String>()
        );
        let rows = [detail_row("cargo", Some(0.0), Some(0.0))];
        let overview = report_lines(&report, &rows, false, 10, None, 80).join("\n");
        assert!(overview.contains("iface0"));
        assert!(overview.contains("cargo"));
        assert!(!overview.contains("iface11"));
        assert!(
            report_lines(&report, &rows, false, 10, Some(10), 80)
                .join("\n")
                .contains("iface11")
        );
    }

    #[test]
    fn compact_rate_rows_keep_selected_reading_within_terminal_width() {
        let graph = rate_chart("Write", "", &[Some(512.0), Some(2048.0)], (1, Some(2048.0)));
        assert!(graph.contains("2.0 KiB/s"));
        assert!(graph.starts_with("Write  "));
    }

    #[test]
    fn application_overview_keeps_basename_visible() {
        assert_eq!(
            fit_name("/very/long/prefix/bin/worker", 50, false),
            "worker"
        );
        let row = detail_row("/very/long/prefix/bin/worker", Some(1024.0), Some(0.0));
        let rendered = app_table_lines(&[row], false, 50).remove(1);
        assert!(rendered.contains("worker"));
        assert!(UnicodeWidthStr::width(rendered.as_str()) <= 50);
    }

    #[test]
    fn realistic_80_column_overview_keeps_summary_interface_and_three_apps() {
        let report = concat!(
            "Interval (2026-12-13 12:00:00, 2026-12-13 12:00:05] local\n",
            "CPU 75.00%  RAM 1024.0 / 8192.0 MiB  Coverage: sampled\n",
            "Disk   Read 12.3 MiB/s  Write 1.2 MiB/s\n",
            "Memory PSI   Some 0.12%  Full 0.00%\n",
            "CPU temperature   55.0 °C\n",
            "Interfaces\n",
            "  eth0  RX 12.3 MiB/s  TX 2.0 MiB/s\n",
            "  wlan0  RX 1.0 KiB/s  TX 1.0 KiB/s\n",
            "Applications (CPU in machine-wide percentage points, RSS at interval end)\n",
            "  70.00 pp      50.00 MiB  Read 12.34 KiB/s  Write 1.0 B/s  /opt/bin/worker-one\n",
            "  20.00 pp      25.00 MiB  Read 1.0 KiB/s  Write 2.0 B/s  /opt/bin/worker-two\n",
            "  10.00 pp      10.00 MiB  Read 0 B/s  Write 0 B/s  /opt/bin/worker-three\n",
            "Unattributed CPU: 0.00 pp\n",
        );
        let rows = [
            detail_row("/opt/bin/worker-one", Some(12.34 * 1024.0), Some(1.0)),
            detail_row("/opt/bin/worker-two", Some(1024.0), Some(2.0)),
            detail_row("/opt/bin/worker-three", Some(0.0), Some(0.0)),
        ];
        let overview = report_lines(report, &rows, false, 8, None, 80).join("\n");
        assert!(overview.contains("Interval (2026-12-13"));
        assert!(overview.contains("CPU 75.00%"));
        assert!(overview.contains("Memory PSI"));
        assert!(overview.contains("eth0"));
        assert!(!overview.contains("wlan0"));
        assert!(overview.contains("worker-one"));
        assert!(overview.contains("worker-two"));
        assert!(overview.contains("worker-three"));

        let full = report_lines(report, &rows, false, 8, Some(0), 80).join("\n");
        assert!(full.starts_with("Interval (2026-12-13"));
        assert!(full.contains("Disk   Read"));
    }

    #[test]
    fn footer_at_80_columns_keeps_quit_visible() {
        let timeline = Timeline {
            points: Vec::new(),
            selected: 0,
            page_size: 61,
            window: None,
            latest_end: None,
            live: false,
            zoom: Zoom::Samples,
            automatic_axis: true,
            by_process: false,
            focus: Focus::Overview,
            overview_sort: None,
            sort: SortOrder {
                field: SortField::Cpu,
                ascending: false,
            },
            report: String::new(),
            application_rows: Vec::new(),
            scroll: None,
            overlay: None,
            notice: String::new(),
            pin: None,
        };
        let lines = timeline.lines((80, 24));
        let footer = lines.last().unwrap();
        assert!(footer.contains("q quit"));
        let mut chars = footer.chars();
        let mut width = 0;
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                while chars.next().is_some_and(|ch| ch != 'm') {}
            } else {
                width += 1;
            }
        }
        assert!(width <= 80);
    }
}
