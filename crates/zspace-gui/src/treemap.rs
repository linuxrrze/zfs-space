//! Squarified treemap layout (Bruls, Huizing, van Wijk 2000).

use eframe::egui::{Pos2, Rect, pos2};

/// Lay out `values` (any order, all >= 0) in `area`. Returns one rect per
/// value, in input order; zero values get an empty rect.
pub fn squarify(values: &[f64], area: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::NOTHING; values.len()];
    let total: f64 = values.iter().sum();
    if total <= 0.0 || area.width() <= 0.0 || area.height() <= 0.0 {
        return out;
    }
    let mut order: Vec<usize> = (0..values.len()).filter(|&i| values[i] > 0.0).collect();
    order.sort_by(|&a, &b| values[b].total_cmp(&values[a]));
    // Scale values to areas in pixels.
    let scale = (area.width() * area.height()) as f64 / total;
    let areas: Vec<f64> = order.iter().map(|&i| values[i] * scale).collect();

    let mut rect = area;
    let mut start = 0;
    while start < areas.len() {
        let short = rect.width().min(rect.height()) as f64;
        // Grow the row while the worst aspect ratio improves.
        let mut end = start + 1;
        while end < areas.len() && worst(&areas[start..=end], short) <= worst(&areas[start..end], short) {
            end += 1;
        }
        let row = &areas[start..end];
        let row_sum: f64 = row.iter().sum();
        let thickness = (row_sum / short) as f32;
        let horizontal = rect.width() >= rect.height();
        let mut offset = 0.0f32;
        for (k, a) in row.iter().enumerate() {
            let len = (*a / row_sum) as f32 * short as f32;
            let r = if horizontal {
                // Column on the left side.
                Rect::from_min_max(
                    pos2(rect.min.x, rect.min.y + offset),
                    pos2(rect.min.x + thickness, rect.min.y + offset + len),
                )
            } else {
                // Row along the top.
                Rect::from_min_max(
                    pos2(rect.min.x + offset, rect.min.y),
                    pos2(rect.min.x + offset + len, rect.min.y + thickness),
                )
            };
            out[order[start + k]] = r;
            offset += len;
        }
        rect = if horizontal {
            Rect::from_min_max(Pos2::new(rect.min.x + thickness, rect.min.y), rect.max)
        } else {
            Rect::from_min_max(Pos2::new(rect.min.x, rect.min.y + thickness), rect.max)
        };
        start = end;
    }
    out
}

/// Worst aspect ratio of a row of areas laid along a side of length `short`.
fn worst(row: &[f64], short: f64) -> f64 {
    let sum: f64 = row.iter().sum();
    let max = row.iter().cloned().fold(f64::MIN, f64::max);
    let min = row.iter().cloned().fold(f64::MAX, f64::min);
    let s2 = sum * sum;
    let w2 = short * short;
    (w2 * max / s2).max(s2 / (w2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(r: &Rect) -> f64 {
        if r.is_positive() {
            (r.width() * r.height()) as f64
        } else {
            0.0
        }
    }

    #[test]
    fn areas_are_proportional_and_inside() {
        let bounds = Rect::from_min_max(pos2(0.0, 0.0), pos2(600.0, 400.0));
        let values = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0, 0.0];
        let rects = squarify(&values, bounds);
        let total: f64 = values.iter().sum();
        for (v, r) in values.iter().zip(&rects) {
            let want = v / total * 240_000.0;
            assert!((area(r) - want).abs() < 1.0, "{v}: {} vs {want}", area(r));
            if *v > 0.0 {
                assert!(bounds.expand(0.01).contains_rect(*r));
            }
        }
        // No two tiles overlap.
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let o = rects[i].intersect(rects[j]);
                assert!(!o.is_positive() || area(&o) < 0.5, "{i} and {j} overlap");
            }
        }
    }

    #[test]
    fn empty_input() {
        let bounds = Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0));
        assert!(squarify(&[], bounds).is_empty());
        assert!(!squarify(&[0.0], bounds)[0].is_positive());
    }
}
