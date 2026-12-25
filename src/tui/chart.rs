use crate::query::Point;
use std::ops::Range;

pub(super) const LABEL_WIDTH: usize = 7;
pub(super) const SELECTED_COLOR: &str = "\x1b[38;5;51m";

struct Scale {
    low: f64,
    high: f64,
}

impl Scale {
    fn new(points: &[Option<f64>], automatic: bool) -> Self {
        let full = Self {
            low: 0.0,
            high: 100.0,
        };
        if !automatic {
            return full;
        }
        let mut values = points.iter().flatten().copied();
        let Some(first) = values.next() else {
            return full;
        };
        let (min, max) = values.fold((first, first), |(min, max), value| {
            (min.min(value), max.max(value))
        });
        let span = max - min;
        let step: f64 = if span <= 1.0 {
            0.1
        } else if span <= 10.0 {
            1.0
        } else {
            5.0
        };
        let margin = (span * 0.08).max(step / 2.0);
        Self {
            low: (((min - margin) / step).floor() * step).clamp(0.0, 100.0 - step),
            high: (((max + margin) / step).ceil() * step).clamp(step, 100.0),
        }
    }

    fn levels(&self, value: f64, rows: usize) -> usize {
        let position = ((value - self.low) / (self.high - self.low)).clamp(0.0, 1.0);
        ((position * (rows * 8) as f64).round() as usize).max(1)
    }
}

pub(super) fn usage_color(value: Option<f64>, color: &str) -> &str {
    match value {
        Some(value) if value >= 90.0 => "\x1b[38;5;196m",
        Some(value) if value >= 75.0 => "\x1b[38;5;220m",
        Some(_) => color,
        None => "\x1b[38;5;245m",
    }
}

pub(super) fn percent_chart(
    name: &str,
    color: &str,
    points: &[Option<f64>],
    selected: (usize, Option<f64>),
    rows: usize,
    automatic: bool,
) -> Vec<String> {
    debug_assert!(rows > 0);
    const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let scale = Scale::new(points, automatic);
    let reading = selected
        .1
        .map_or_else(|| "—".into(), |pct| format!("{pct:.2}%"));
    let axis = format!(" · Axis {:.2}–{:.2}%", scale.low, scale.high);
    let mut result = vec![format!("{color} {name}\x1b[0m  Selected {reading}{axis}")];
    let levels: Vec<_> = points
        .iter()
        .map(|pct| pct.map(|pct| scale.levels(pct, rows)))
        .collect();
    for row in (0..rows).rev() {
        let tick = scale.low + (scale.high - scale.low) * (row + 1) as f64 / rows as f64;
        let mut line = format!("\x1b[2m{tick:>6.2}\x1b[0m ");
        let mut active_color = "";
        for (column, level) in levels.iter().enumerate() {
            let glyph = match level {
                Some(height) => BARS[height.saturating_sub(row * 8).min(8)],
                None if row == 0 => '·',
                None => ' ',
            };
            let value = points[column];
            let cell_color = if column == selected.0 && glyph != ' ' {
                SELECTED_COLOR
            } else {
                usage_color(value, color)
            };
            if active_color != cell_color {
                line.push_str(cell_color);
                active_color = cell_color;
            }
            line.push(glyph);
        }
        line.push_str("\x1b[0m");
        result.push(line);
    }
    result
}

/// Render an expanded rate graph for a focused network or disk metric.
pub(super) fn rate_plot(
    name: &str,
    color: &str,
    points: &[Option<f64>],
    selected: (usize, Option<f64>),
    rows: usize,
) -> Vec<String> {
    debug_assert!(rows > 0);
    const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let peak = points.iter().flatten().copied().reduce(f64::max);
    let peak_label = peak.map_or_else(|| "—".into(), format_rate);
    let peak = peak.unwrap_or(0.0);
    let reading = selected.1.map_or_else(|| "—".into(), format_rate);
    let mut output = vec![format!(
        "{color} {name}\x1b[0m  Selected {reading} · Peak {peak_label}"
    )];
    for row in (0..rows).rev() {
        let percent = (row + 1) * 100 / rows;
        let mut line = format!("\x1b[2m{percent:>5}%\x1b[0m ");
        let mut active_color = "";
        for (column, value) in points.iter().enumerate() {
            let glyph = value.map_or_else(
                || if row == 0 { '·' } else { ' ' },
                |rate| {
                    let height = if peak <= 0.0 {
                        1
                    } else {
                        ((rate / peak * (rows * 8) as f64).round() as usize).max(1)
                    };
                    BARS[height.saturating_sub(row * 8).min(8)]
                },
            );
            let cell_color = if column == selected.0 && glyph != ' ' {
                SELECTED_COLOR
            } else if value.is_some() {
                color
            } else {
                "\x1b[38;5;245m"
            };
            if active_color != cell_color {
                line.push_str(cell_color);
                active_color = cell_color;
            }
            line.push(glyph);
        }
        line.push_str("\x1b[0m");
        output.push(line);
    }
    output
}

/// Render one rate series as a compact graph with its selected reading.
/// Values are scaled to the peak visible in the current time window.
pub(super) fn rate_chart(
    name: &str,
    color: &str,
    points: &[Option<f64>],
    selected: (usize, Option<f64>),
) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let peak = points
        .iter()
        .flatten()
        .copied()
        .reduce(f64::max)
        .unwrap_or(0.0);
    let reading = selected.1.map_or_else(|| "—".into(), format_rate);
    let mut line = format!("{name:<7}");
    let mut active_color = "";
    for (column, value) in points.iter().enumerate() {
        let glyph = value.map_or('·', |rate| {
            BARS[((rate / peak.max(1.0) * 7.0).round() as usize).min(7)]
        });
        let cell_color = if column == selected.0 {
            SELECTED_COLOR
        } else if value.is_some() {
            color
        } else {
            "\x1b[38;5;245m"
        };
        if active_color != cell_color {
            line.push_str(cell_color);
            active_color = cell_color;
        }
        line.push(glyph);
    }
    line.push_str(&format!("\x1b[0m {reading:>11}"));
    line
}

pub(super) fn format_rate(value: f64) -> String {
    let units = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let mut scaled = value.max(0.0);
    let mut unit = 0;
    while scaled >= 1024.0 && unit + 1 < units.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{scaled:.0} {}", units[unit])
    } else {
        format!("{scaled:.1} {}", units[unit])
    }
}

/// Split a chronological point series into equal time slots.
///
/// Each returned range indexes `points`; slots are `(left, right]`, so the
/// lower zoom bound is excluded and the upper bound is included. Empty slots
/// are represented by empty ranges. Points inside a slot are retained together
/// so a renderer can preserve bursts when aggregating their values.
pub(super) fn bucket_ranges(
    points: &[Point],
    after_us: i64,
    through_us: i64,
    width: usize,
) -> Vec<Range<usize>> {
    if width == 0 {
        return Vec::new();
    }

    let mut point = points.partition_point(|p| p.end_us <= after_us);
    if through_us <= after_us {
        return vec![point..point; width];
    }
    let mut ranges = Vec::with_capacity(width);
    let span = (through_us as i128 - after_us as i128) as u128;

    for column in 0..width {
        let start = point;
        let upper = span * (column + 1) as u128;
        while point < points.len() {
            // Compare to the column's right edge without rounding it first.
            let delta = (points[point].end_us as i128 - after_us as i128) as u128;
            if delta * width as u128 > upper {
                break;
            }
            point += 1;
        }
        ranges.push(start..point);
    }

    ranges
}

#[cfg(test)]
mod tests {
    use super::usage_color;
    use super::{
        SELECTED_COLOR, Scale, bucket_ranges, format_rate, percent_chart, rate_chart, rate_plot,
    };
    use crate::query::Point;
    use std::ops::Range;

    fn points(times: &[i64]) -> Vec<Point> {
        times
            .iter()
            .map(|&end_us| Point {
                start_us: end_us - 1,
                end_us,
                cpu: Some(end_us as f64),
                ram: None,
                cpu_temp_c: None,
                net_rx_bytes_per_sec: None,
                net_tx_bytes_per_sec: None,
                net_interface: None,
                disk_read_bytes_per_sec: None,
                disk_write_bytes_per_sec: None,
            })
            .collect()
    }

    fn indices(ranges: &[Range<usize>]) -> Vec<Vec<usize>> {
        ranges.iter().map(|r| r.clone().collect()).collect()
    }

    #[test]
    fn local_axis_separates_close_readings_without_changing_their_value() {
        let points = [Some(69.90), Some(70.05), Some(70.20), None];
        let scale = Scale::new(&points, true);
        assert!(scale.low <= 69.9 && scale.high >= 70.2 && scale.high - scale.low < 1.0);
        assert!(scale.levels(69.90, 3) + 8 < scale.levels(70.20, 3));

        let lines = percent_chart("RAM %", "", &points, (1, points[1]), 3, true);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("Selected 70.05%"));
        assert!(lines[3].contains("·"));
        let fixed = percent_chart("RAM %", "", &points, (1, points[1]), 3, false);
        assert!(fixed[0].contains("Axis 0.00–100.00%"));
    }

    #[test]
    fn selection_colors_only_the_filled_part_of_the_bar() {
        for color in ["\x1b[38;5;75m", "\x1b[38;5;114m"] {
            let points = [Some(12.5), Some(12.5), Some(100.0)];
            let lines = percent_chart("Usage %", color, &points, (1, points[1]), 2, false);
            assert!(lines[1].ends_with("\x1b[38;5;196m█\x1b[0m"));
            assert!(lines[2].contains(&format!("{SELECTED_COLOR}▂")));
            assert!(lines[2].ends_with("\x1b[38;5;196m█\x1b[0m"));
            assert!(lines.iter().all(|line| !line.contains("\x1b[7m")));
        }
    }

    #[test]
    fn usage_colors_are_independent_of_axis_scale() {
        assert_eq!(usage_color(Some(74.99), "base"), "base");
        assert_eq!(usage_color(Some(75.), "base"), "\x1b[38;5;220m");
        assert_eq!(usage_color(Some(90.), "base"), "\x1b[38;5;196m");
        assert_ne!(usage_color(None, "base"), "base");
    }

    #[test]
    fn bounds_are_strict_lower_and_inclusive_upper() {
        let data = points(&[0, 1, 5, 10, 11]);
        assert_eq!(
            indices(&bucket_ranges(&data, 0, 10, 2)),
            vec![vec![1, 2], vec![3]]
        );
    }

    #[test]
    fn empty_time_slots_remain_as_gaps() {
        let data = points(&[1, 10]);
        assert_eq!(
            indices(&bucket_ranges(&data, 0, 12, 4)),
            vec![vec![0], vec![], vec![], vec![1]]
        );
    }

    #[test]
    fn bursts_stay_together_in_a_single_slot() {
        let data = points(&[2, 4, 4, 4, 6, 9]);
        let ranges = bucket_ranges(&data, 0, 10, 2);
        assert_eq!(indices(&ranges), vec![vec![0, 1, 2, 3], vec![4, 5]]);
        assert_eq!(
            ranges
                .iter()
                .map(|range| range.end - range.start)
                .sum::<usize>(),
            data.len()
        );
    }

    #[test]
    fn handles_full_signed_time_range_without_overflow() {
        let data = points(&[i64::MIN + 1, 0, i64::MAX]);
        assert_eq!(
            indices(&bucket_ranges(&data, i64::MIN, i64::MAX, 2)),
            vec![vec![0], vec![1, 2]]
        );
    }

    #[test]
    fn rate_graph_formats_readings_and_scales_to_visible_peak() {
        let color = "\x1b[38;5;75m";
        let points = vec![Some(1.0); 61];
        let graph = rate_chart("Write", color, &points, (60, Some(123.4 * 1024.0 * 1024.0)));
        assert!(graph.contains("123.4 MiB/s"));
        assert!(graph.contains(&format!("{SELECTED_COLOR}█\x1b[0m")));
        assert_eq!(visible_width(&graph), 80);
        assert_eq!(format_rate(0.0), "0 B/s");
    }

    #[test]
    fn absent_rates_do_not_report_a_measured_zero_peak() {
        let graph = rate_plot("TX", "", &[None], (0, None), 1);
        assert!(graph[0].contains("Peak —"));
    }

    #[test]
    fn expanded_rate_plot_highlights_selection_and_marks_missing_data() {
        let color = "\x1b[38;5;39m";
        let points = [Some(0.0), Some(1024.0), None, Some(4096.0)];
        let graph = rate_plot("RX", color, &points, (1, points[1]), 3);
        assert_eq!(graph.len(), 4);
        assert!(graph[0].contains("Selected 1.0 KiB/s"));
        assert!(graph.iter().any(|line| line.contains("\x1b[38;5;245m·")));
        assert!(graph.iter().any(|line| line.contains(SELECTED_COLOR)));
    }

    fn visible_width(text: &str) -> usize {
        let mut chars = text.chars().peekable();
        let mut width = 0;
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                while chars.next().is_some_and(|ch| ch != 'm') {}
            } else {
                width += 1;
            }
        }
        width
    }
}
