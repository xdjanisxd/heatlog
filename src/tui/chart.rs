use crate::query::Point;
use std::ops::Range;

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
    use super::bucket_ranges;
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
            })
            .collect()
    }

    fn indices(ranges: &[Range<usize>]) -> Vec<Vec<usize>> {
        ranges.iter().map(|r| r.clone().collect()).collect()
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
}
