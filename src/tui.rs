use std::io::{self, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Local, Utc};

use crate::query::{Point, detail, history};

const LABEL_WIDTH: usize = 7;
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
            for &byte in &bytes[..len] {
                if let Some(key) = input.decode(byte) {
                    if key == Key::Quit {
                        return Ok(());
                    }
                    redraw |= timeline.update(dir, key, size.1)?;
                }
            }

            let new_size = terminal_size()?;
            if redraw || new_size != size {
                size = new_size;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Older,
    Newer,
    PageOlder,
    PageNewer,
    First,
    Latest,
    DetailsUp,
    DetailsDown,
    Processes,
    Overview,
    Quit,
}

#[derive(Default)]
enum Input {
    #[default]
    Plain,
    Escape,
    Sequence {
        parameter: u8,
    },
}

impl Input {
    fn decode(&mut self, byte: u8) -> Option<Key> {
        let state = std::mem::take(self);
        if byte == b'\x1b' {
            *self = Self::Escape;
            return None;
        }
        match state {
            Self::Plain => match byte {
                b'h' => Some(Key::Older),
                b'l' => Some(Key::Newer),
                b'k' => Some(Key::DetailsUp),
                b'j' => Some(Key::DetailsDown),
                b'p' => Some(Key::Processes),
                b'o' => Some(Key::Overview),
                b'q' | 3 | 4 => Some(Key::Quit),
                _ => None,
            },
            Self::Escape => {
                if matches!(byte, b'[' | b'O') {
                    *self = Self::Sequence { parameter: 0 };
                    None
                } else {
                    self.decode(byte)
                }
            }
            Self::Sequence { parameter } => match byte {
                b'A' => Some(Key::DetailsUp),
                b'B' => Some(Key::DetailsDown),
                b'C' => Some(Key::Newer),
                b'D' => Some(Key::Older),
                b'H' => Some(Key::First),
                b'F' => Some(Key::Latest),
                b'~' => match parameter {
                    1 | 7 => Some(Key::First),
                    4 | 8 => Some(Key::Latest),
                    5 => Some(Key::PageOlder),
                    6 => Some(Key::PageNewer),
                    _ => None,
                },
                b'0'..=b'9' => {
                    *self = Self::Sequence {
                        parameter: parameter.saturating_mul(10).saturating_add(byte - b'0'),
                    };
                    None
                }
                0x20..=0x3f => {
                    *self = Self::Sequence { parameter: u8::MAX };
                    None
                }
                _ => None,
            },
        }
    }
}

struct Timeline {
    points: Vec<Point>,
    selected: usize,
    page_size: usize,
    newer_pages: Vec<i64>,
    by_process: bool,
    report: String,
    scroll: Option<usize>,
}

impl Timeline {
    fn open(dir: &Path, page_size: usize) -> crate::Result<Self> {
        let mut timeline = Self {
            points: Vec::new(),
            selected: 0,
            page_size,
            newer_pages: Vec::new(),
            by_process: false,
            report: String::new(),
            scroll: None,
        };
        timeline.latest(dir)?;
        Ok(timeline)
    }

    fn latest(&mut self, dir: &Path) -> crate::Result<()> {
        self.points = history(dir, i64::MAX, self.page_size)?;
        self.selected = self.points.len().saturating_sub(1);
        self.newer_pages.clear();
        self.refresh_detail(dir)
    }

    fn refresh_detail(&mut self, dir: &Path) -> crate::Result<()> {
        self.report = match self.points.get(self.selected) {
            Some(point) => detail(dir, point.end_us, self.by_process)?.text,
            None => "No recorded history.".into(),
        };
        self.scroll = None;
        Ok(())
    }

    fn older_page(&mut self, dir: &Path) -> crate::Result<bool> {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return Ok(false);
        };
        let before = first.end_us.saturating_sub(1);
        let points = history(dir, before, self.page_size)?;
        if points.is_empty() {
            return Ok(false);
        }
        // Freeze the visible latest page so a new sample can't shift it as we navigate.
        self.newer_pages.push(last.end_us);
        self.points = points;
        self.selected = self.points.len() - 1;
        Ok(true)
    }

    fn newer_page(&mut self, dir: &Path) -> crate::Result<bool> {
        let Some(before) = self.newer_pages.pop() else {
            return Ok(false);
        };
        self.points = history(dir, before, self.page_size)?;
        self.selected = 0;
        Ok(true)
    }

    fn update(&mut self, dir: &Path, key: Key, height: usize) -> crate::Result<bool> {
        match key {
            Key::Older if self.selected > 0 => self.selected -= 1,
            Key::Newer if self.selected + 1 < self.points.len() => self.selected += 1,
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
            Key::Processes => self.by_process = !self.by_process,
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
            Key::Quit => return Ok(false),
        }
        self.refresh_detail(dir)?;
        Ok(true)
    }

    fn detail_capacity(&self, height: usize) -> usize {
        let graph_rows = if self.points.is_empty() { 0 } else { 4 };
        height.saturating_sub(3 + graph_rows)
    }

    fn lines(&self, (width, height): (usize, usize)) -> Vec<String> {
        let mode = if self.by_process {
            "Processes"
        } else {
            "Applications"
        };
        let mut lines = vec![format!("\x1b[1;36m Heatlog\x1b[0m  History · {mode}")];
        if height < 9 || width <= LABEL_WIDTH {
            lines.push("Enlarge the terminal to view history. q quit".into());
            return lines;
        }

        let chart_width = width - LABEL_WIDTH;
        let start = self
            .selected
            .saturating_sub(chart_width / 2)
            .min(self.points.len().saturating_sub(chart_width));
        let visible = &self.points[start..self.points.len().min(start + chart_width)];
        let selected = self.selected.saturating_sub(start);
        if !visible.is_empty() {
            lines.push(format!(
                "       {} – {}    · gap",
                clock(visible[0].start_us, "%b %d %H:%M:%S"),
                clock(visible[visible.len() - 1].end_us, "%b %d %H:%M:%S"),
            ));
            lines.push(sparkline(
                " CPU % ",
                "\x1b[38;5;75m",
                visible.iter().map(|point| point.cpu),
            ));
            lines.push(sparkline(
                " RAM % ",
                "\x1b[38;5;114m",
                visible.iter().map(|point| point.ram),
            ));
            lines.push(format!("       {}\x1b[1;36m▲\x1b[0m", " ".repeat(selected)));
        }
        lines.push(String::new());

        let show_help = if width >= 80 {
            " ←/→ interval · PgUp/Dn page · End latest · ↑/↓ details · p toggle · q quit"
        } else {
            " q quit  ←/→ time  PgUp/Dn page  End latest  ↑/↓ detail  p mode"
        };
        let available = self.detail_capacity(height);
        lines.extend(report_lines(&self.report, available, self.scroll));
        lines.resize(height - 1, String::new());
        lines.push(format!("\x1b[2m{show_help}\x1b[0m"));
        lines
    }
}

fn clock(at_us: i64, pattern: &str) -> String {
    DateTime::<Utc>::from_timestamp_micros(at_us)
        .map(|utc| utc.with_timezone(&Local).format(pattern).to_string())
        .unwrap_or_else(|| at_us.to_string())
}

fn sparkline(label: &str, color: &str, points: impl Iterator<Item = Option<f64>>) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let graph: String = points
        .map(|point| match point {
            Some(percent) => BARS[(percent.clamp(0.0, 100.0) * 0.07).round() as usize],
            None => '·',
        })
        .collect();
    format!("{label}{color}{graph}\x1b[0m")
}

fn report_lines(report: &str, available: usize, scroll: Option<usize>) -> Vec<String> {
    let mut lines: Vec<_> = report.lines().collect();
    let interface = lines.iter().position(|line| line.starts_with("Interfaces"));
    let apps = lines
        .iter()
        .position(|line| line.starts_with("Applications") || line.starts_with("Processes"));
    if let (None, Some(interface), Some(apps)) = (scroll, interface, apps) {
        // Leave room for ranked rows if numerous interfaces fill the overview.
        let keep_until = interface + 1 + available.saturating_sub(interface) / 3;
        if keep_until + 1 < apps && apps + 3 > available {
            lines.splice(keep_until..apps, ["  … more interfaces (↓ details)"]);
        }
    }

    lines
        .into_iter()
        .skip(scroll.unwrap_or_default())
        .take(available)
        .map(|line| {
            let clean: String = line
                .chars()
                .map(|char| if char.is_control() { ' ' } else { char })
                .collect();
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
    fn input_decodes_normal_and_application_keys_across_reads() {
        let mut input = Input::default();
        let first: Vec<_> = b"\x1b[D\x1bO"
            .iter()
            .filter_map(|&byte| input.decode(byte))
            .collect();
        let next: Vec<_> = b"C\x1b[5~\x1b[6~\x1b[4~\x1b[Ap\x03"
            .iter()
            .filter_map(|&byte| input.decode(byte))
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
                Key::Quit,
            ]
        );
    }

    #[test]
    fn plots_preserve_gaps_and_percent_extremes() {
        assert_eq!(
            sparkline("CPU ", "", [Some(0.0), None, Some(100.0)].into_iter()),
            "CPU ▁·█\x1b[0m"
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
