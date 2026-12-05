//! Region-level typesetting over Prelum's box/glue model.
//!
//! The kernel takes a styled character stream and a region box, builds a
//! Prelum node list, runs Knuth-Plass, and resolves the packed lines back to
//! placed glyphs.  It is deliberately independent of PDF, fonts and rendering:
//! the caller supplies a Metrics implementation and receives positions in
//! region-local points.
//!
//! This is the M4 PoC.  Each glyph is followed by a Prelum tag carrying its
//! index in the input glyph stream, so a placed glyph points back at the source
//! item even when equal glyphs would be indistinguishable.  Hyphenation and
//! shaping are not applied yet; BreakPlan's ranges take over once they insert
//! nodes.

use prelum_box::{Dimensions, Glue, GlueSetting, HList, Node, Order, Scaled, Target};
use prelum_par::{break_lines, Params, Shape};

#[cfg(feature = "placement")]
pub mod placement;

/// Points in the public API.
pub type Pt = f64;
/// Font id, as Prelum's node model expects.
pub type FontId = u16;
/// Opaque host style id.
pub type StyleId = u32;

const SCALED_PER_PT: f64 = 65536.0;
const EJECT_PENALTY: i32 = -10_000;
const INF_PENALTY: i32 = 10_000;

/// One rectangular region to set text into.  Coordinates are region-local:
/// x grows to the right, the baseline grid grows down from the top edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionBox {
    pub width: Pt,
    pub height: Pt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
    Justify,
}

/// Paragraph-level constraints.  Character-level size/style live on
/// StyledChar; this is the region's layout policy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParagraphStyle {
    /// Baseline-to-baseline distance.  Zero falls back to 1.2 x the largest
    /// character size on the line.
    pub leading: Pt,
    pub align: Align,
    pub first_line_indent: Pt,
    pub space_stretch: f32,
    pub space_shrink: f32,
    pub tolerance: i32,
    pub line_penalty: i32,
    pub hyphen_penalty: i32,
    /// Fraction of the region height text may use; overflow is reported when
    /// the placed lines exceed it.
    pub usable_height: f64,
}

impl Default for ParagraphStyle {
    fn default() -> Self {
        Self {
            leading: 0.0,
            align: Align::Left,
            first_line_indent: 0.0,
            space_stretch: 1.0,
            space_shrink: 1.0,
            tolerance: 200,
            line_penalty: 10,
            hyphen_penalty: 50,
            usable_height: 1.0,
        }
    }
}

/// One source character with its face and style.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StyledChar {
    pub ch: char,
    pub font: FontId,
    pub style: StyleId,
    pub size: Pt,
}

/// The input stream: characters, explicit penalties and hard breaks.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Char(StyledChar),
    /// A break opportunity with a TeX penalty (0 is a good break, >= 10000
    /// is no break).
    Penalty(i32),
    /// A forced line break.
    Break,
}

/// The metrics the kernel needs.  Advances and spaces are in points at the
/// requested size; a font that cannot set a character returns None.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpaceMetrics {
    pub width: Pt,
    pub stretch: Pt,
    pub shrink: Pt,
}

pub trait Metrics {
    fn advance(&self, font: FontId, ch: char, size: Pt) -> Option<Pt>;
    fn ascent(&self, _font: FontId, size: Pt) -> Pt {
        size * 0.8
    }
    fn descent(&self, _font: FontId, size: Pt) -> Pt {
        size * 0.2
    }
    fn space(&self, _font: FontId, size: Pt) -> SpaceMetrics {
        let width = size * 0.25;
        SpaceMetrics {
            width,
            stretch: width * 0.5,
            shrink: width / 3.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphMeta {
    pub ch: char,
    pub font: FontId,
    pub style: StyleId,
    pub size: Pt,
    /// The input item that produced this glyph.
    pub source: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedGlyph {
    pub ch: char,
    pub font: FontId,
    pub style: StyleId,
    pub size: Pt,
    /// The input item that produced this glyph.
    pub source: usize,
    /// Region-local x, from the left edge.
    pub x: Pt,
    /// Region-local baseline, measured down from the top edge.
    pub baseline: Pt,
    pub advance: Pt,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedLine {
    pub glyphs: Vec<PlacedGlyph>,
    /// Text of the placed glyphs, with interword glue as spaces.
    pub text: String,
    pub width: Pt,
    pub badness: i32,
    pub overfull: bool,
    pub hyphenated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypesetRegion {
    pub lines: Vec<PlacedLine>,
    pub height: Pt,
    pub overflow: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypesetError {
    InvalidRegion,
    ValueOutOfRange,
    UnsupportedChar(char),
    InternalMapping,
}

impl core::fmt::Display for TypesetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidRegion => write!(f, "region width must be positive and finite"),
            Self::ValueOutOfRange => write!(f, "a dimension is outside Prelum's scaled range"),
            Self::UnsupportedChar(ch) => write!(f, "the font has no metrics for {ch:?}"),
            Self::InternalMapping => write!(f, "line glyphs do not match the input glyph stream"),
        }
    }
}

impl std::error::Error for TypesetError {}

fn scaled(value: Pt) -> Result<Scaled, TypesetError> {
    let raw = (value * SCALED_PER_PT).round();
    if !raw.is_finite() || raw < f64::from(i32::MIN) || raw > f64::from(i32::MAX) {
        return Err(TypesetError::ValueOutOfRange);
    }
    Ok(raw as i32)
}

fn scaled_positive(value: Pt) -> Result<Scaled, TypesetError> {
    if value < 0.0 {
        return Err(TypesetError::ValueOutOfRange);
    }
    scaled(value)
}

fn fil_glue() -> Glue {
    Glue::new(0, 1, 0).with_stretch_order(Order::Fil)
}

fn alignment_skips(align: Align) -> (Glue, Glue) {
    match align {
        Align::Left => (Glue::ZERO, fil_glue()),
        Align::Right => (fil_glue(), Glue::ZERO),
        Align::Center => (fil_glue(), fil_glue()),
        Align::Justify => (Glue::ZERO, Glue::ZERO),
    }
}

/// Whether a CJK pair admits a break between the characters, and with what
/// penalty.  This is the PoC's kinsoku: a small closing/opening set, not a
/// full JIS/GB rule table.
fn cjk_break_penalty(previous: char, next: char) -> Option<i32> {
    if !is_cjk(previous) || !is_cjk(next) {
        return None;
    }
    if no_break_before(next) || no_break_after(previous) {
        Some(INF_PENALTY)
    } else {
        Some(0)
    }
}

fn is_cjk(ch: char) -> bool {
    let code = ch as u32;
    (0x3400..=0x4DBF).contains(&code)
        || (0x4E00..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0x3040..=0x30FF).contains(&code)
        || (0xAC00..=0xD7AF).contains(&code)
        || (0xFF01..=0xFF60).contains(&code)
        || (0x3000..=0x303F).contains(&code)
}

fn no_break_before(ch: char) -> bool {
    matches!(
        ch,
        '、' | '。'
            | '，'
            | '．'
            | '！'
            | '？'
            | '；'
            | '：'
            | '）'
            | '］'
            | '｝'
            | '」'
            | '』'
            | '】'
            | '》'
            | '〉'
            | '〕'
            | '・'
            | '～'
            | '…'
            | '‥'
    )
}

fn no_break_after(ch: char) -> bool {
    matches!(
        ch,
        '（' | '［' | '｛' | '「' | '『' | '【' | '《' | '〈' | '〔'
    )
}

/// Typeset the item stream into the region.
///
/// Coordinates in the result are region-local and y-down (Prelum's page
/// convention).  A caller writing a PDF subtracts the baseline from the
/// region top, or uses the region's affine to map into page space.
pub fn typeset(
    region: RegionBox,
    style: &ParagraphStyle,
    items: &[Item],
    metrics: &dyn Metrics,
) -> Result<TypesetRegion, TypesetError> {
    if !region.width.is_finite() || region.width <= 0.0 {
        return Err(TypesetError::InvalidRegion);
    }
    let width = scaled(region.width)?;

    let mut nodes: Vec<Node> = Vec::new();
    let mut glyphs: Vec<GlyphMeta> = Vec::new();
    if style.first_line_indent > 0.0 {
        let indent = scaled(style.first_line_indent)?;
        nodes.push(Node::HList(HList {
            list: Vec::new(),
            dims: Dimensions::new(indent, 0, 0),
            shift: 0,
            setting: GlueSetting::NORMAL,
        }));
    }

    let mut previous_char: Option<char> = None;
    let mut previous_was_space = false;
    for (source, item) in items.iter().enumerate() {
        match item {
            Item::Break => {
                nodes.push(Node::penalty(EJECT_PENALTY));
                previous_char = None;
                previous_was_space = false;
            }
            Item::Penalty(penalty) => {
                nodes.push(Node::penalty(*penalty));
            }
            Item::Char(styled) if styled.ch == '\n' => {
                nodes.push(Node::penalty(EJECT_PENALTY));
                previous_char = None;
                previous_was_space = false;
            }
            Item::Char(styled) if styled.ch.is_whitespace() => {
                if previous_was_space {
                    continue;
                }
                let space = metrics.space(styled.font, styled.size);
                let glue = Glue::new(
                    scaled_positive(space.width)?,
                    scaled_positive(space.stretch * f64::from(style.space_stretch.max(0.0)))?,
                    scaled_positive(space.shrink * f64::from(style.space_shrink.max(0.0)))?,
                );
                nodes.push(Node::glue(glue));
                previous_char = None;
                previous_was_space = true;
            }
            Item::Char(styled) => {
                if let Some(previous) = previous_char {
                    if let Some(penalty) = cjk_break_penalty(previous, styled.ch) {
                        nodes.push(Node::penalty(penalty));
                    }
                }
                let advance = metrics
                    .advance(styled.font, styled.ch, styled.size)
                    .ok_or(TypesetError::UnsupportedChar(styled.ch))?;
                let dims = Dimensions::new(
                    scaled_positive(advance)?,
                    scaled_positive(metrics.ascent(styled.font, styled.size))?,
                    scaled_positive(metrics.descent(styled.font, styled.size))?,
                );
                let glyph_index = glyphs.len();
                nodes.push(Node::glyph(styled.font, styled.ch as u32, dims));
                // The tag is the glyph's index in the input glyph stream.  It
                // is zero-sized, survives packing, and keeps equal glyphs on
                // the right line distinguishable.
                let tag = u32::try_from(glyph_index).map_err(|_| TypesetError::ValueOutOfRange)?;
                nodes.push(Node::Tag(tag));
                glyphs.push(GlyphMeta {
                    ch: styled.ch,
                    font: styled.font,
                    style: styled.style,
                    size: styled.size,
                    source,
                });
                previous_char = Some(styled.ch);
                previous_was_space = false;
            }
        }
    }

    let (left_skip, right_skip) = alignment_skips(style.align);
    // A centred or right-aligned last line must let leftskip/rightskip absorb
    // the slack; a fil parfillskip would share it and pull the text back
    // toward the left.  Left/justify keep the TeX default so the last line is
    // ragged at the right.
    let par_fillskip = match style.align {
        Align::Left | Align::Justify => fil_glue(),
        Align::Right | Align::Center => Glue::ZERO,
    };
    let params = Params {
        width,
        par_fillskip,
        left_skip,
        right_skip,
        pretolerance: 100,
        tolerance: style.tolerance.max(0),
        line_penalty: style.line_penalty,
        hyphen_penalty: style.hyphen_penalty,
        ex_hyphen_penalty: style.hyphen_penalty,
        adj_demerits: 10_000,
        double_hyphen_demerits: 10_000,
        final_hyphen_demerits: 5_000,
        emergency_stretch: 0,
    };

    let broken = break_lines(&nodes, &params, Shape::default(), None);

    let mut lines = Vec::with_capacity(broken.len());
    for line in &broken {
        // Each glyph is followed by a zero-sized Node::Tag carrying its index
        // in the glyphs vector.  The tag survives packing and stays on the
        // glyph's line, so equal glyphs stay distinguishable and the placed
        // glyph can point back at the input item.  BreakPlan's plain_ranges
        // takes over once hyphenation or reshaping inserts nodes.
        let mut line_meta: Vec<Option<GlyphMeta>> = Vec::with_capacity(line.nodes.len());
        let mut pending_glyph: Option<u32> = None;
        for node in &line.nodes {
            match node {
                Node::Glyph(glyph) => {
                    if pending_glyph.is_some() {
                        return Err(TypesetError::InternalMapping);
                    }
                    line_meta.push(None);
                    pending_glyph = Some(glyph.ch);
                }
                Node::Tag(id) => {
                    let Some(ch) = pending_glyph.take() else {
                        return Err(TypesetError::InternalMapping);
                    };
                    let meta = *glyphs
                        .get(*id as usize)
                        .ok_or(TypesetError::InternalMapping)?;
                    if meta.ch as u32 != ch {
                        return Err(TypesetError::InternalMapping);
                    }
                    let index = line_meta
                        .len()
                        .checked_sub(1)
                        .ok_or(TypesetError::InternalMapping)?;
                    line_meta[index] = Some(meta);
                    line_meta.push(None);
                }
                Node::Ligature(_) | Node::Word(_) => {
                    return Err(TypesetError::InternalMapping);
                }
                _ => {
                    if pending_glyph.is_some() {
                        return Err(TypesetError::InternalMapping);
                    }
                    line_meta.push(None);
                }
            }
        }
        if pending_glyph.is_some() {
            return Err(TypesetError::InternalMapping);
        }

        let packed = HList::packed(line.nodes.clone(), Target::To(params.width));
        let packed_width = f64::from(packed.dims.width) / SCALED_PER_PT;
        let packed_node = Node::HList(packed);
        let mut placed = Vec::new();
        let mut line_text = String::new();
        let mut visited = 0usize;
        visit_positions(&packed_node, &mut |node, x, baseline| {
            let meta = line_meta.get(visited).copied().flatten();
            visited += 1;
            match node {
                Node::Glue(_) => {
                    if !line_text.is_empty() && !line_text.ends_with(' ') {
                        line_text.push(' ');
                    }
                }
                Node::Glyph(glyph) => {
                    let Some(meta) = meta else {
                        return;
                    };
                    line_text.push(meta.ch);
                    placed.push(PlacedGlyph {
                        ch: meta.ch,
                        font: meta.font,
                        style: meta.style,
                        size: meta.size,
                        source: meta.source,
                        x: f64::from(x) / SCALED_PER_PT,
                        baseline: f64::from(baseline) / SCALED_PER_PT,
                        advance: f64::from(glyph.dims.width) / SCALED_PER_PT,
                    });
                }
                _ => {}
            }
        });
        if visited != line_meta.len() {
            return Err(TypesetError::InternalMapping);
        }

        lines.push(PlacedLine {
            glyphs: placed,
            text: line_text.trim_end().to_string(),
            width: packed_width,
            badness: line.badness,
            overfull: line.overfull,
            hyphenated: line.hyphenated,
        });
    }

    let count = lines.len();
    let fallback_leading = items
        .iter()
        .filter_map(|item| match item {
            Item::Char(styled) => Some(styled.size),
            _ => None,
        })
        .fold(0.0, f64::max)
        * 1.2;
    let leading = if style.leading > 0.0 {
        style.leading
    } else {
        fallback_leading
    };
    let height = count as f64 * leading;
    let limit = region.height * style.usable_height.max(0.0);
    Ok(TypesetRegion {
        lines,
        height,
        overflow: height > limit,
    })
}

fn visit_positions(node: &Node, visit: &mut impl FnMut(&Node, Scaled, Scaled)) {
    prelum_box::visit_positions(node, visit);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mono {
        advance: Pt,
    }

    impl Metrics for Mono {
        fn advance(&self, _font: FontId, ch: char, _size: Pt) -> Option<Pt> {
            if ch.is_whitespace() {
                None
            } else {
                Some(self.advance)
            }
        }

        fn space(&self, _font: FontId, _size: Pt) -> SpaceMetrics {
            SpaceMetrics {
                width: self.advance,
                stretch: self.advance / 2.0,
                shrink: self.advance / 3.0,
            }
        }
    }

    fn chars(text: &str, size: Pt) -> Vec<Item> {
        text.chars()
            .map(|ch| {
                Item::Char(StyledChar {
                    ch,
                    font: 0,
                    style: 0,
                    size,
                })
            })
            .collect()
    }

    fn mono(advance: Pt) -> Mono {
        Mono { advance }
    }

    #[test]
    fn left_aligned_text_wraps_at_spaces() {
        let out = typeset(
            RegionBox {
                width: 30.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &chars("aa aa aa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 3);
        assert!(out.lines.iter().all(|line| line.glyphs.len() == 2));
        assert_eq!(out.lines[0].glyphs[0].x, 0.0);
        assert_eq!(out.lines[0].glyphs[1].x, 10.0);
    }

    #[test]
    fn placed_glyphs_point_back_to_their_input_items() {
        let out = typeset(
            RegionBox {
                width: 30.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &chars("aa aa aa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        let sources: Vec<Vec<usize>> = out
            .lines
            .iter()
            .map(|line| line.glyphs.iter().map(|glyph| glyph.source).collect())
            .collect();
        // The spaces are items 2 and 5, so the second line starts at 3.
        assert_eq!(sources, vec![vec![0, 1], vec![3, 4], vec![6, 7]]);
    }

    #[test]
    fn a_penalty_does_not_shift_the_source_index() {
        let mut items = chars("aaaa", 10.0);
        items.insert(2, Item::Penalty(0));
        let out = typeset(
            RegionBox {
                width: 25.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &items,
            &mono(10.0),
        )
        .expect("typeset");
        let sources: Vec<Vec<usize>> = out
            .lines
            .iter()
            .map(|line| line.glyphs.iter().map(|glyph| glyph.source).collect())
            .collect();
        assert_eq!(sources, vec![vec![0, 1], vec![3, 4]]);
    }

    #[test]
    fn justify_stretches_the_interword_glue() {
        let style = ParagraphStyle {
            align: Align::Justify,
            ..ParagraphStyle::default()
        };
        let out = typeset(
            RegionBox {
                width: 55.0,
                height: 100.0,
            },
            &style,
            &chars("aa aa aa aa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 2);
        let first = &out.lines[0];
        assert_eq!(first.glyphs.len(), 4);
        // Two glyphs, then a stretched space, then the next word.
        assert!(
            first.glyphs[2].x > 25.0,
            "space was not stretched: {:?}",
            first.glyphs
        );
        assert!((first.width - 55.0).abs() < 1e-6);
    }

    #[test]
    fn center_alignment_offsets_the_line() {
        let style = ParagraphStyle {
            align: Align::Center,
            ..ParagraphStyle::default()
        };
        let out = typeset(
            RegionBox {
                width: 100.0,
                height: 100.0,
            },
            &style,
            &chars("aa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 1);
        assert!((out.lines[0].glyphs[0].x - 40.0).abs() < 0.1);
    }

    #[test]
    fn cjk_breaks_between_characters_without_spaces() {
        let out = typeset(
            RegionBox {
                width: 20.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &chars("你好世界", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 2);
        assert_eq!(out.lines[0].glyphs.len(), 2);
        assert_eq!(out.lines[1].glyphs.len(), 2);
        assert_eq!(out.lines[0].glyphs[0].x, 0.0);
        assert_eq!(out.lines[0].glyphs[1].x, 10.0);
    }

    #[test]
    fn styles_follow_glyphs_across_lines() {
        let items: Vec<Item> = "aa aa aa"
            .chars()
            .enumerate()
            .map(|(index, ch)| {
                Item::Char(StyledChar {
                    ch,
                    font: 0,
                    style: if index < 5 { 7 } else { 9 },
                    size: 10.0,
                })
            })
            .collect();
        let out = typeset(
            RegionBox {
                width: 30.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &items,
            &mono(10.0),
        )
        .expect("typeset");
        let styles: Vec<StyleId> = out
            .lines
            .iter()
            .flat_map(|line| line.glyphs.iter().map(|glyph| glyph.style))
            .collect();
        assert_eq!(styles, vec![7, 7, 7, 7, 9, 9]);
    }

    #[test]
    fn a_forced_break_starts_a_new_line() {
        let mut items = chars("aa", 10.0);
        items.push(Item::Break);
        items.extend(chars("aa", 10.0));
        let out = typeset(
            RegionBox {
                width: 100.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &items,
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 2);
    }

    #[test]
    fn first_line_indent_offsets_the_first_line() {
        let style = ParagraphStyle {
            first_line_indent: 20.0,
            ..ParagraphStyle::default()
        };
        let out = typeset(
            RegionBox {
                width: 100.0,
                height: 100.0,
            },
            &style,
            &chars("aaaa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 1);
        assert!((out.lines[0].glyphs[0].x - 20.0).abs() < 0.1);
    }

    #[test]
    fn overflow_is_reported_against_the_region_height() {
        let style = ParagraphStyle {
            leading: 20.0,
            ..ParagraphStyle::default()
        };
        let out = typeset(
            RegionBox {
                width: 30.0,
                height: 10.0,
            },
            &style,
            &chars("aa aa aa", 10.0),
            &mono(10.0),
        )
        .expect("typeset");
        assert_eq!(out.lines.len(), 3);
        assert!(out.overflow);
    }

    #[test]
    fn unsupported_characters_are_an_error() {
        struct NoMetrics;
        impl Metrics for NoMetrics {
            fn advance(&self, _font: FontId, _ch: char, _size: Pt) -> Option<Pt> {
                None
            }
        }
        let result = typeset(
            RegionBox {
                width: 100.0,
                height: 100.0,
            },
            &ParagraphStyle::default(),
            &chars("a", 10.0),
            &NoMetrics,
        );
        assert_eq!(result, Err(TypesetError::UnsupportedChar('a')));
    }
}
