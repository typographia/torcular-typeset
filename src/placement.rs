//! Convert typeset lines into the neutral placement consumed by write-back.

use crate::TypesetRegion;
use torcular_docmodel::{LinePlacement, UnitId, UnitPlacement};

/// Convert a typeset region to a unit placement.
///
/// Each placed line becomes one overlay line.  The line text comes from the
/// typesetter (interword glue is a space); x is the first glyph origin and y
/// is its baseline, both in page points.
#[must_use]
pub fn unit_placement(unit: UnitId, page: u32, region: &TypesetRegion) -> UnitPlacement {
    let mut lines = Vec::new();
    for line in &region.lines {
        if line.text.is_empty() {
            continue;
        }
        let Some(first) = line.glyphs.first() else {
            continue;
        };
        let size = line
            .glyphs
            .iter()
            .map(|glyph| glyph.size)
            .fold(0.0, f64::max);
        lines.push(LinePlacement {
            text: line.text.clone(),
            x: first.x as f32,
            y: first.baseline as f32,
            size: size as f32,
        });
    }
    let anchor = lines.first();
    UnitPlacement {
        unit,
        page,
        x: anchor.map_or(0.0, |line| line.x),
        y: anchor.map_or(0.0, |line| line.y),
        size: anchor.map_or(0.0, |line| line.size),
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlacedGlyph, PlacedLine};

    fn line(text: &str, x: f64, baseline: f64, size: f64) -> PlacedLine {
        PlacedLine {
            glyphs: vec![PlacedGlyph {
                ch: text.chars().next().unwrap_or(' '),
                font: 0,
                style: 0,
                size,
                source: 0,
                x,
                baseline,
                advance: 5.0,
            }],
            text: text.to_string(),
            width: 5.0,
            badness: 0,
            overfull: false,
            hyphenated: false,
        }
    }

    #[test]
    fn typeset_lines_become_unit_placements() {
        let region = TypesetRegion {
            lines: vec![line("A B", 10.0, 100.0, 12.0), line("C", 10.0, 118.0, 12.0)],
            height: 130.0,
            overflow: false,
        };
        let placement = unit_placement(7, 3, &region);
        assert_eq!(placement.unit, 7);
        assert_eq!(placement.page, 3);
        assert_eq!(placement.lines.len(), 2);
        assert_eq!(placement.lines[0].text, "A B");
        assert_eq!(placement.lines[0].x, 10.0);
        assert_eq!(placement.lines[0].y, 100.0);
        assert_eq!(placement.lines[0].size, 12.0);
        assert_eq!(placement.x, 10.0);
        assert_eq!(placement.y, 100.0);
    }
}
