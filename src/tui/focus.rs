use super::Point;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Focus {
    Overview,
    Cpu,
    Ram,
    Disk,
    Network,
}

impl Focus {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Cpu => "CPU",
            Self::Ram => "RAM",
            Self::Disk => "Disk",
            Self::Network => "Network",
        }
    }

    pub(super) fn value(self, point: &Point) -> Option<f64> {
        match self {
            // CPU is the default signal used to navigate the unfiltered overview.
            Self::Overview | Self::Cpu => point.cpu,
            Self::Ram => point.ram,
            Self::Disk => Some(point.disk_read_bytes_per_sec? + point.disk_write_bytes_per_sec?),
            Self::Network => Some(point.net_rx_bytes_per_sec? + point.net_tx_bytes_per_sec?),
        }
    }

    /// Finds the next strict local maximum, with flat peaks represented by
    /// their first point. Gaps split the series and cannot be crossed.
    pub(super) fn peak(self, points: &[Point], selected: usize, forward: bool) -> Option<usize> {
        if points.len() < 3 {
            return None;
        }

        let mut candidates = 1..points.len() - 1;
        if forward {
            candidates.start = selected.saturating_add(1).max(1);
            candidates.find(|&i| self.is_peak(points, i))
        } else {
            candidates.end = candidates.end.min(selected);
            candidates.rfind(|&i| self.is_peak(points, i))
        }
    }

    fn is_peak(self, points: &[Point], index: usize) -> bool {
        let Some(value) = self.value(&points[index]) else {
            return false;
        };

        // Only the first member of a plateau may be a peak. Its left side
        // must be lower, and the point immediately after the plateau must be
        // lower as well. Missing readings break the candidate.
        let Some(left) = self.value(&points[index - 1]) else {
            return false;
        };
        if left >= value || points[index - 1].end_us < points[index].start_us {
            return false;
        }

        let mut after = index + 1;
        while after < points.len() {
            if points[after - 1].end_us < points[after].start_us {
                return false;
            }
            let Some(next) = self.value(&points[after]) else {
                return false;
            };
            if next < value {
                return true;
            }
            if next > value {
                return false;
            }
            after += 1;
        }
        false
    }

    /// Selects the highest-reading point in a zoomed graph column.
    /// Ties and wholly missing columns select the first point in the range.
    pub(super) fn busiest(self, points: &[Point], range: Range<usize>) -> usize {
        let Some(slice) = points.get(range.clone()) else {
            return range.start;
        };
        let Some((offset, _)) = slice
            .iter()
            .enumerate()
            .filter_map(|(offset, point)| self.value(point).map(|value| (offset, value)))
            .max_by(|(left_offset, left), (right_offset, right)| {
                left.total_cmp(right)
                    // max_by keeps the right item on equality, so reverse the
                    // offset tie break to keep the earliest point.
                    .then_with(|| right_offset.cmp(left_offset))
            })
        else {
            return range.start;
        };
        range.start + offset
    }
}

#[cfg(test)]
mod tests {
    use super::Focus;
    use crate::query::Point;

    fn point(cpu: Option<f64>, ram: Option<f64>) -> Point {
        Point {
            start_us: 0,
            end_us: 1,
            cpu,
            ram,
            cpu_temp_c: None,
            net_rx_bytes_per_sec: None,
            net_tx_bytes_per_sec: None,
            net_interface: None,
            disk_read_bytes_per_sec: None,
            disk_write_bytes_per_sec: None,
        }
    }

    fn series(values: &[Option<f64>]) -> Vec<Point> {
        values.iter().map(|value| point(*value, None)).collect()
    }

    #[test]
    fn labels_and_values_cover_each_focus() {
        let mut p = point(Some(32.0), Some(48.0));
        p.disk_read_bytes_per_sec = Some(10.0);
        p.disk_write_bytes_per_sec = Some(4.0);
        p.net_rx_bytes_per_sec = Some(8.0);
        p.net_tx_bytes_per_sec = Some(3.0);

        assert_eq!(Focus::Overview.label(), "Overview");
        assert_eq!(Focus::Cpu.label(), "CPU");
        assert_eq!(Focus::Ram.label(), "RAM");
        assert_eq!(Focus::Disk.label(), "Disk");
        assert_eq!(Focus::Network.label(), "Network");
        assert_eq!(Focus::Overview.value(&p), Some(32.0));
        assert_eq!(Focus::Cpu.value(&p), Some(32.0));
        assert_eq!(Focus::Ram.value(&p), Some(48.0));
        assert_eq!(Focus::Disk.value(&p), Some(14.0));
        assert_eq!(Focus::Network.value(&p), Some(11.0));
    }

    #[test]
    fn combined_focus_requires_both_directions() {
        let mut p = point(None, None);
        p.disk_read_bytes_per_sec = Some(5.0);
        p.net_tx_bytes_per_sec = Some(7.0);
        assert_eq!(Focus::Disk.value(&p), None);
        assert_eq!(Focus::Network.value(&p), None);
    }

    #[test]
    fn peak_navigation_finds_local_maxima_in_each_direction() {
        let points = series(&[Some(0.0), Some(2.0), Some(0.0), Some(3.0), Some(1.0)]);
        assert_eq!(Focus::Cpu.peak(&points, 0, true), Some(1));
        assert_eq!(Focus::Cpu.peak(&points, 1, true), Some(3));
        assert_eq!(Focus::Cpu.peak(&points, 4, false), Some(3));
        assert_eq!(Focus::Cpu.peak(&points, 3, false), Some(1));
    }

    #[test]
    fn plateau_peak_uses_first_point_and_never_returns_its_interior() {
        let points = series(&[Some(0.0), Some(4.0), Some(4.0), Some(4.0), Some(1.0)]);
        assert_eq!(Focus::Cpu.peak(&points, 0, true), Some(1));
        assert_eq!(Focus::Cpu.peak(&points, 1, true), None);
        assert_eq!(Focus::Cpu.peak(&points, 4, false), Some(1));
    }

    #[test]
    fn gaps_and_endpoints_are_not_peak_candidates() {
        let points = series(&[
            Some(9.0),
            Some(1.0),
            Some(3.0),
            None,
            Some(1.0),
            Some(4.0),
            Some(0.0),
            Some(8.0),
        ]);
        assert_eq!(Focus::Cpu.peak(&points, 0, true), Some(5));
        assert_eq!(Focus::Cpu.peak(&points, 5, true), None);
        assert_eq!(Focus::Cpu.peak(&points, 7, false), Some(5));
    }

    #[test]
    fn a_missing_time_interval_breaks_a_plateau() {
        let mut points = series(&[Some(0.), Some(3.), Some(3.), Some(0.)]);
        points[2].start_us = 10;
        points[2].end_us = 11;
        assert_eq!(Focus::Cpu.peak(&points, 0, true), None);
    }

    #[test]
    fn busiest_uses_focused_values_and_keeps_earliest_tie() {
        let mut points = vec![
            point(Some(1.0), Some(10.0)),
            point(Some(5.0), Some(2.0)),
            point(Some(5.0), Some(3.0)),
        ];
        assert_eq!(Focus::Cpu.busiest(&points, 0..3), 1);
        assert_eq!(Focus::Ram.busiest(&points, 0..3), 0);
        points[2].disk_read_bytes_per_sec = Some(20.0);
        points[2].disk_write_bytes_per_sec = Some(10.0);
        points[1].disk_read_bytes_per_sec = Some(15.0);
        points[1].disk_write_bytes_per_sec = Some(15.0);
        assert_eq!(Focus::Disk.busiest(&points, 1..3), 1);
    }

    #[test]
    fn busiest_missing_or_empty_range_returns_range_start() {
        let points = series(&[None, None, Some(2.0)]);
        assert_eq!(Focus::Cpu.busiest(&points, 0..2), 0);
        assert_eq!(Focus::Cpu.busiest(&points, 2..2), 2);
        assert_eq!(Focus::Cpu.busiest(&points, 8..9), 8);
    }
}
