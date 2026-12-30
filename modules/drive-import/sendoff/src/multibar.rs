//! Weighted multi-segment bar in half-cell resolution (§ display), ported from
//! a known-good Julia implementation. Glyphs: '━' whole cell, '╺' leading
//! half, '╸' trailing half.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

pub struct Segment {
    pub weight: f64,
    pub style: Style,
}

/// Half-cell widths per non-zero segment: exact total, min 1, largest-remainder
/// rebalancing. Pure — property-tested for exactness and visibility.
///
/// # Preconditions
/// `weights` must be non-empty with every element strictly positive, and
/// `weights.len() <= width_cells as usize` — n segments physically require
/// at least n cells (one ink half plus one gap half each, minus the final
/// gap). Callers filter/fold segments to satisfy this before calling. The
/// total returned is exactly `2*width_cells − n + 1` halves — i.e. the ink
/// halves plus exactly one gap half between each pair of adjacent segments
/// sum to `2*width_cells`.
pub fn halfcell_widths(weights: &[f64], width_cells: u16) -> Vec<u32> {
    debug_assert!(!weights.is_empty(), "halfcell_widths requires >=1 segment");
    debug_assert!(
        weights.iter().all(|w| *w > 0.0),
        "halfcell_widths requires strictly positive weights"
    );
    debug_assert!(
        weights.len() <= width_cells as usize,
        "halfcell_widths requires at most one segment per cell"
    );
    let n = weights.len();
    let total_halves = (2 * width_cells as i64 - n as i64 + 1) as f64;
    let sum: f64 = weights.iter().sum();
    let mut halves: Vec<i64> = weights
        .iter()
        .map(|w| ((w / sum) * total_halves).round().max(1.0) as i64)
        .collect();
    // Rebalance rounding drift by repeatedly adjusting the largest segment
    // (weighted so no segment is drained below its 1-half minimum).
    let mut drift = halves.iter().sum::<i64>() - total_halves as i64;
    while drift != 0 {
        let step = drift.signum();
        let idx = (0..n)
            .filter(|&i| step < 0 || halves[i] > 1)
            .max_by(|&a, &b| {
                (weights[a] * halves[b] as f64)
                    .partial_cmp(&(weights[b] * halves[a] as f64))
                    .unwrap()
            })
            .expect("some segment can absorb the drift");
        halves[idx] -= step;
        drift -= step;
    }
    halves.into_iter().map(|h| h as u32).collect()
}

/// One half-cell of the render stream: ink belonging to segment index `i`, or
/// an inter-segment gap. Exactly one gap sits between adjacent segments, so
/// pairing the stream into cells never puts two different segments — or two
/// gaps — in the same cell.
type Halfcell = Option<usize>;

/// Flatten segment weights into a half-cell stream: `h_i` ink halves per
/// segment, separated by a single gap half. Total length is always even
/// (`2*width_cells`), which `render` relies on when pairing into cells.
fn halfcell_stream(halves: &[u32]) -> Vec<Halfcell> {
    let mut stream = Vec::new();
    for (i, &h) in halves.iter().enumerate() {
        if i > 0 {
            stream.push(None);
        }
        stream.extend(std::iter::repeat_n(Some(i), h as usize));
    }
    stream
}

/// One rendered cell: the glyph and which segment (if any) styles it. A gap
/// cell (both halves `None`) cannot occur — the stream always has an odd
/// number of ink halves separated by single gaps, so cell boundaries never
/// align two gap halves together.
fn cell_glyph(left: Halfcell, right: Halfcell) -> (char, usize) {
    match (left, right) {
        (Some(a), Some(b)) => {
            debug_assert_eq!(a, b, "adjacent segments must be separated by a gap half");
            ('━', a)
        }
        (Some(a), None) => ('╸', a),
        (None, Some(b)) => ('╺', b),
        (None, None) => unreachable!("half-cell stream never yields an empty cell"),
    }
}

/// Render to a styled Line. Segment boundaries land on half cells: a segment
/// ending mid-cell draws '╸'; the next starts with '╺'. Exactly `width_cells`
/// glyphs are emitted, by construction: the half-cell stream (ink plus one
/// gap between segments) always totals `2*width_cells` halves.
pub fn render(width_cells: u16, segments: &[Segment]) -> Line<'static> {
    if width_cells == 0 {
        return Line::default();
    }
    let nonzero: Vec<&Segment> = segments.iter().filter(|s| s.weight > 0.0).collect();
    if nonzero.is_empty() {
        return Line::default();
    }
    // n segments need >= n cells; fold any surplus into one tail segment
    // (styled after its largest-weight member) rather than overdrawing.
    let effective: Vec<(f64, Style)> = if nonzero.len() > width_cells as usize {
        fold_surplus_segments(&nonzero, width_cells as usize)
    } else {
        nonzero.iter().map(|s| (s.weight, s.style)).collect()
    };
    let weights: Vec<f64> = effective.iter().map(|&(w, _)| w).collect();
    let halves = halfcell_widths(&weights, width_cells);
    let stream = halfcell_stream(&halves);
    debug_assert_eq!(stream.len(), 2 * width_cells as usize, "stream covers the bar exactly");
    let glyphs: Vec<(char, usize)> = stream
        .chunks_exact(2)
        .map(|pair| cell_glyph(pair[0], pair[1]))
        .collect();
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_idx = glyphs[0].1;
    for &(glyph, idx) in &glyphs {
        if idx != run_idx {
            spans.push(Span::styled(std::mem::take(&mut run), effective[run_idx].1));
            run_idx = idx;
        }
        run.push(glyph);
    }
    spans.push(Span::styled(run, effective[run_idx].1));
    Line::from(spans)
}

/// Merge segments beyond `width_cells − 1` into a single tail entry so the
/// segment count never exceeds the cell count. The merged entry's weight is
/// the sum of the folded weights; its style is taken from the largest-weight
/// segment among them (a tie keeps the earliest).
fn fold_surplus_segments(nonzero: &[&Segment], width_cells: usize) -> Vec<(f64, Style)> {
    let keep = width_cells.saturating_sub(1);
    let mut effective: Vec<(f64, Style)> =
        nonzero[..keep].iter().map(|s| (s.weight, s.style)).collect();
    let tail = &nonzero[keep..];
    let dominant = tail
        .iter()
        .fold(tail[0], |best, s| if s.weight > best.weight { s } else { best });
    let tail_weight: f64 = tail.iter().map(|s| s.weight).sum();
    effective.push((tail_weight, dominant.style));
    effective
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn widths_are_exact_and_all_visible(
            weights in proptest::collection::vec(1.0f64..1000.0, 1..6),
            width in 10u16..120) {
            let halves = halfcell_widths(&weights, width);
            let expected_total = 2 * width as u32 - weights.len() as u32 + 1;
            prop_assert_eq!(halves.iter().sum::<u32>(), expected_total, "total width exact");
            prop_assert!(halves.iter().all(|h| *h >= 1), "every non-zero segment visible");
        }

        #[test]
        fn render_is_width_exact_and_covers_every_segment(
            weights in proptest::collection::vec(1.0f64..1000.0, 1..8),
            width in 1u16..120) {
            use ratatui::style::{Color, Style};
            let segments: Vec<Segment> = weights
                .iter()
                .enumerate()
                .map(|(i, &weight)| Segment { weight, style: Style::default().fg(Color::Indexed(i as u8)) })
                .collect();
            let line = render(width, &segments);
            let total_chars: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
            prop_assert_eq!(total_chars, width as usize, "rendered width matches width_cells");
            if segments.len() <= width as usize {
                for seg in &segments {
                    prop_assert!(
                        line.spans.iter().any(|s| s.style == seg.style),
                        "every input segment's style appears in at least one span"
                    );
                }
            }
        }
    }

    #[test]
    fn render_folds_surplus_segments_without_overdraw() {
        use ratatui::style::{Color, Style};
        let segments: Vec<Segment> = (0..5)
            .map(|i| Segment { weight: 1.0, style: Style::default().fg(Color::Indexed(i)) })
            .collect();
        let line = render(4, &segments);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text.chars().count(), 4, "renders exactly width_cells chars");
    }

    #[test]
    fn render_produces_expected_glyphs() {
        use ratatui::style::Style;
        let line = render(
            10,
            &[
                Segment {
                    weight: 1.0,
                    style: Style::default(),
                },
                Segment {
                    weight: 1.0,
                    style: Style::default(),
                },
            ],
        );
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.chars().all(|c| matches!(c, '━' | '╺' | '╸')),
            "only bar glyphs: {text}"
        );
    }
}
