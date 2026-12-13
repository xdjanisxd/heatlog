use std::io::{self, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, Utc};

use crate::query::apps::{Application, ApplicationPoint, application_history, search_applications};
use crate::query::timeline::{frame_at_or_nearest, history_forward, history_window};
use crate::query::{Point, ReportOptions, SortField, SortOrder, detail_with_options, history};

mod chart;
mod input;

use chart::{LABEL_WIDTH, SELECTED_COLOR, bucket_ranges, percent_chart};
use input::{Input, Key};

const STDIN: libc::c_int = libc::STDIN_FILENO;
const STDOUT: libc::c_int = libc::STDOUT_FILENO;
const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn run(dir: &Path) -> crate::Result<()> {
    let mut terminal = Terminal::open()?;
    let mut size = terminal_size()?;
    let mut timeline = Timeline::open(dir, size.0.saturating_sub(LABEL_WIDTH).max(1))?;
    let mut input = Input::default();
    let mut bytes = [0_u8; 32];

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
                timeline.page_size = size.0.saturating_sub(LABEL_WIDTH).max(1);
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
    zoom: Zoom,
    automatic_axis: bool,
    by_process: bool,
    sort: SortOrder,
    report: String,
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
            zoom: Zoom::Samples,
            automatic_axis: true,
            by_process: false,
            sort: SortOrder {
                field: SortField::Cpu,
                ascending: false,
            },
            report: String::new(),
            scroll: None,
            overlay: None,
            notice: String::new(),
            pin: None,
        };
        timeline.latest(dir)?;
        Ok(timeline)
    }

    fn latest(&mut self, dir: &Path) -> crate::Result<()> {
        self.latest_end = history(dir, i64::MAX, 1)?.first().map(|point| point.end_us);
        if let Some(end) = self.latest_end {
            self.load_ending(dir, end)?;
        } else {
            self.points.clear();
            self.window = None;
        }
        self.refresh_detail(dir)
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
        self.report = match self.points.get(self.selected) {
            Some(point) => {
                let options = ReportOptions {
                    by_process: self.by_process,
                    sort: Some(self.sort),
                };
                detail_with_options(dir, point.end_us, options)?.text
            }
            None => "No recorded history.".into(),
        };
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
            // The detail for a zoomed column opens at its busiest CPU sample.
            self.selected = range
                .clone()
                .max_by(|&left, &right| {
                    self.points[left]
                        .cpu
                        .partial_cmp(&self.points[right].cpu)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(range.start);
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

    fn update_overlay(&mut self, dir: &Path, overlay: Overlay, key: Key) -> crate::Result<()> {
        match overlay {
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
            self.update_overlay(dir, overlay, key)?;
            return Ok(true);
        }
        self.notice.clear();
        match key {
            Key::Older | Key::Newer if self.select_column(key) => {}
            Key::Older | Key::PageOlder => {
                if !self.older_page(dir)? {
                    return Ok(false);
                }
            }
            Key::Newer | Key::PageNewer => {
                if !self.newer_page(dir)? {
                    return Ok(false);
                }
            }
            Key::First => self.selected = 0,
            Key::Latest => {
                self.latest(dir)?;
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
                    SortField::Ram => SortField::Name,
                    SortField::Name => SortField::Cpu,
                };
                self.sort = SortOrder {
                    field,
                    ascending: matches!(field, SortField::Name),
                };
            }
            Key::ReverseSort => self.sort.ascending = !self.sort.ascending,
            Key::DetailsUp => {
                self.scroll = self.scroll.and_then(|row| row.checked_sub(1));
                return Ok(true);
            }
            Key::DetailsDown => {
                let last = self
                    .report
                    .lines()
                    .count()
                    .saturating_sub(self.detail_capacity(height));
                self.scroll = Some(self.scroll.map_or(1, |row| row + 1).min(last));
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
        let detail = if height >= 24 && self.pin.is_none() {
            10
        } else if height >= 24 {
            8
        } else {
            5
        };
        (height.saturating_sub(8 + self.pin_rows(height) + detail) / 2).min(7)
    }

    fn detail_capacity(&self, height: usize) -> usize {
        if self.overlay.is_some() {
            return height.saturating_sub(4);
        }
        let graph_rows = if self.points.is_empty() {
            0
        } else {
            4 + 2 * self.plot_rows(height)
        };
        height.saturating_sub(4 + graph_rows + self.pin_rows(height))
    }

    fn lines(&self, (width, height): (usize, usize)) -> Vec<String> {
        let mode = if self.by_process {
            "Processes"
        } else {
            "Applications"
        };
        let field = match self.sort.field {
            SortField::Cpu => "CPU",
            SortField::Ram => "RAM",
            SortField::Name => "Name",
        };
        let direction = if self.sort.ascending { '↑' } else { '↓' };
        let zoom = self.zoom.label();
        let mut lines = vec![format!(
            "\x1b[1;36m Heatlog\x1b[0m  History · {mode} · Sort: {field} {direction} · Zoom: {zoom}"
        )];
        if height < 9 || width <= LABEL_WIDTH {
            lines.push("Enlarge the terminal to view history. q quit".into());
            return lines;
        }

        if self.overlay.is_none() {
            self.history_lines(width, height, &mut lines);
        }
        lines.push(clean_line(&self.notice));

        let available = self.detail_capacity(height);
        let help = match &self.overlay {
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
                lines.extend(report_lines(&self.report, available, self.scroll));
                if width >= 70 {
                    " g time  / find app  u unpin  +/- zoom  p mode  s sort  r flip  q quit"
                } else {
                    " g time  / find  +/- zoom  u unpin  q quit"
                }
            }
        };
        lines.resize(height - 2, String::new());
        let navigation = if self.overlay.is_none() {
            let axis = if self.plot_rows(height) == 0 || !self.automatic_axis {
                "0–100%"
            } else {
                "auto"
            };
            format!(" ←/→ time  PgUp/Dn page  End latest  ↑/↓ detail  a axis ({axis})")
        } else if let Some(point) = self.points.get(self.selected) {
            format!(" Selected date: {}", clock(point.end_us, "%Y-%m-%d"))
        } else {
            String::new()
        };
        lines.push(format!("\x1b[2m{navigation}\x1b[0m"));
        lines.push(format!("\x1b[2m{help}\x1b[0m"));
        lines
    }

    fn history_lines(&self, width: usize, height: usize, lines: &mut Vec<String>) {
        let ranges = self.ranges(width - LABEL_WIDTH);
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
            lines.push(format!(
                "       {} – {}    · gap{}",
                clock(from, "%b %d %H:%M:%S"),
                clock(through, "%b %d %H:%M:%S"),
                if self.window.is_some() {
                    " · column peaks"
                } else {
                    ""
                },
            ));
            let chosen = &self.points[self.selected];
            let rows = self.plot_rows(height);
            for (name, color, metric) in [
                (
                    "CPU %",
                    "\x1b[38;5;75m",
                    (|point: &Point| point.cpu) as fn(&Point) -> Option<f64>,
                ),
                ("RAM %", "\x1b[38;5;114m", |point: &Point| point.ram),
            ] {
                let values = ranges.iter().map(|range| {
                    self.points[range.clone()]
                        .iter()
                        .filter_map(metric)
                        .reduce(f64::max)
                });
                if rows == 0 {
                    lines.push(sparkline(&format!(" {name} "), color, values, None));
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
            lines.push(format!("       {}\x1b[1;36m▲\x1b[0m", " ".repeat(column)));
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
        ));
        lines.push(sparkline(
            " P RAM ",
            "\x1b[38;5;114m",
            ram.into_iter()
                .map(|value| value.map(|pct| pct * 100.0 / ram_scale)),
            Some(column),
        ));
        let selected = self.points[self.selected].end_us;
        let selected = pin.slice(selected, selected).last();
        let current_cpu = format_value(selected.and_then(|point| point.cpu), "pp");
        let current_ram = format_value(selected.and_then(|point| point.ram), "%");
        lines.push(format!(" P CPU {current_cpu} (scale {cpu_scale:.3} pp)   P RAM {current_ram} (scale {ram_scale:.3}%)"));
    }
}

fn format_value(value: Option<f64>, unit: &str) -> String {
    value.map_or_else(|| "unknown".into(), |value| format!("{value:.2} {unit}"))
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
) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let mut line = String::from(label);
    line.push_str(color);
    for (column, point) in points.enumerate() {
        let glyph = match point {
            Some(percent) => BARS[(percent.clamp(0.0, 100.0) * 0.07).round() as usize],
            None => '·',
        };
        if selected_column == Some(column) {
            line.push_str(SELECTED_COLOR);
            line.push(glyph);
            line.push_str(color);
        } else {
            line.push(glyph);
        }
    }
    line.push_str("\x1b[0m");
    line
}

fn report_lines(report: &str, available: usize, scroll: Option<usize>) -> Vec<String> {
    let mut lines: Vec<_> = report.lines().collect();
    let interface = lines.iter().position(|line| line.starts_with("Interfaces"));
    let apps = lines
        .iter()
        .position(|line| line.starts_with("Applications") || line.starts_with("Processes"));
    if let (None, Some(interface), Some(apps)) = (scroll, interface, apps) {
        // Leave room for ranked rows if numerous interfaces fill the overview.
        let keep_until = (interface + 1).max(available.saturating_sub(4));
        if keep_until + 1 < apps && apps + 3 > available {
            lines.splice(keep_until..apps, ["  … more interfaces (↓ details)"]);
        }
    }

    lines
        .into_iter()
        .skip(scroll.unwrap_or_default())
        .take(available)
        .map(|line| {
            let clean = clean_line(line);
            if ["Interfaces", "Applications", "Processes"]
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

#[cfg(test)]
mod tests {
    use super::*;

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
            sparkline("CPU ", "", [Some(0.0), None, Some(100.0)].into_iter(), None),
            "CPU ▁·█\x1b[0m"
        );
    }

    #[test]
    fn sparkline_highlights_the_selected_column_even_when_the_app_has_no_value() {
        let points = [Some(0.0), None, Some(100.0)];
        let color = "\x1b[38;5;75m";
        assert_eq!(
            sparkline(" P CPU ", color, points.into_iter(), Some(0)),
            format!(" P CPU {color}{SELECTED_COLOR}▁{color}·█\x1b[0m")
        );
        assert_eq!(
            sparkline(" P CPU ", color, points.into_iter(), Some(1)),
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
        let overview = report_lines(&report, 10, None).join("\n");
        assert!(overview.contains("iface0"));
        assert!(overview.contains("cargo"));
        assert!(overview.contains("more interfaces"));
        assert!(
            report_lines(&report, 10, Some(10))
                .join("\n")
                .contains("iface11")
        );
    }
}
