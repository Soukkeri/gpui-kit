//! Tab characters, which reach to the next tab stop.
//!
//! The platform shapes a tab as whatever glyph the font has for it: nothing at
//! all in many of them, so a file indented with tabs lost its indentation. A
//! tab is shaped as a space instead, which is as long in bytes, and everything
//! after it is moved to the next stop. Carets, clicks and selections read the
//! same layout, so they follow.

use std::borrow::Cow;
use std::sync::Arc;

use gpui::{Font, LineLayout, Pixels, ShapedLine, SharedString, TextRun, Window};

/// The columns a tab at `column` takes: up to the next stop, one at least.
#[inline]
pub(crate) fn tab_columns(column: usize, tab_size: usize) -> usize {
    let tab_size = tab_size.max(1);
    tab_size - column % tab_size
}

/// `text` with its tabs as the spaces they reach over, for whoever measures
/// a line character by character. Read places in it back with
/// [`ExpandedTabs::source_index`].
pub(crate) struct ExpandedTabs<'a> {
    source: &'a str,
    tab_size: usize,
    pub(crate) text: Cow<'a, str>,
}

impl<'a> ExpandedTabs<'a> {
    pub(crate) fn new(source: &'a str, tab_size: usize) -> Self {
        let text = if source.contains('\t') {
            let mut text = String::with_capacity(source.len() * 2);
            let mut column = 0;
            for c in source.chars() {
                let reach = if c == '\t' { tab_columns(column, tab_size) } else { 1 };
                if c == '\t' {
                    text.extend(std::iter::repeat_n(' ', reach));
                } else {
                    text.push(c);
                }
                column += reach;
            }
            Cow::Owned(text)
        } else {
            Cow::Borrowed(source)
        };
        Self { source, tab_size, text }
    }

    /// The place in the source for `index` in the expanded text. One inside a
    /// tab is the place after it: a tab is never cut in two.
    pub(crate) fn source_index(&self, index: usize) -> usize {
        if matches!(self.text, Cow::Borrowed(_)) {
            return index;
        }
        let (mut expanded, mut column) = (0, 0);
        for (ix, c) in self.source.char_indices() {
            if expanded >= index {
                return ix;
            }
            let reach = if c == '\t' { tab_columns(column, self.tab_size) } else { 1 };
            expanded += if c == '\t' { reach } else { c.len_utf8() };
            column += reach;
        }
        self.source.len()
    }

    /// How many characters of the source stand on the first `columns` of it.
    pub(crate) fn source_chars(&self, columns: u32) -> u32 {
        if matches!(self.text, Cow::Borrowed(_)) {
            return columns;
        }
        let mut column = 0;
        let mut chars = 0;
        for c in self.source.chars() {
            if column >= columns as usize {
                break;
            }
            column += if c == '\t' { tab_columns(column, self.tab_size) } else { 1 };
            chars += 1;
        }
        chars
    }
}

/// Shapes one line of an input. The line keeps `text` as its text, tabs
/// included.
pub(crate) fn shape_line(
    text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    tab_size: usize,
    window: &Window,
) -> ShapedLine {
    let text_system = window.text_system();
    let font = runs.first().map(|run| run.font.clone());
    let (true, Some(font)) = (text.contains('\t'), font) else {
        return text_system.shape_line(text, font_size, runs, None);
    };

    let spaces: SharedString = text.replace('\t', " ").into();
    let mut line = text_system.shape_line(spaces, font_size, runs, None);
    let stop = tab_stop(font, font_size, tab_size, window);
    let layout: &mut Arc<LineLayout> = &mut line;
    *layout = Arc::new(stretch_tabs(layout, &text, stop));
    line.text = text;
    line
}

/// The distance between two tab stops: `tab_size` spaces of `font`.
fn tab_stop(font: Font, font_size: Pixels, tab_size: usize, window: &Window) -> Pixels {
    let run = TextRun {
        len: 1,
        font,
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let space = window
        .text_system()
        .shape_line(" ".into(), font_size, &[run], None);
    space.width * tab_size.max(1) as f32
}

/// `layout`, shaped with a space for every tab of `text`, with what comes
/// after each tab moved to the next stop.
fn stretch_tabs(layout: &LineLayout, text: &str, stop: Pixels) -> LineLayout {
    let mut runs = layout.runs.clone();
    if stop <= Pixels::ZERO {
        return with_runs(layout, runs, layout.width);
    }

    let places: Vec<(usize, Pixels)> = layout
        .runs
        .iter()
        .flat_map(|run| run.glyphs.iter().map(|glyph| (glyph.index, glyph.position.x)))
        .collect();
    let mut shift = Pixels::ZERO;
    let mut at = 0;
    for glyph in runs.iter_mut().flat_map(|run| run.glyphs.iter_mut()) {
        glyph.position.x += shift;
        at += 1;
        if text.as_bytes().get(glyph.index) == Some(&b'\t') {
            let end = places.get(at).map_or(layout.width, |(_, x)| *x);
            // A tab that starts on a stop reaches to the one after it, and
            // the positions are sums of fractions: a hundredth is still on it.
            let stops = (glyph.position.x / stop + 0.01).floor() + 1.;
            shift = stop * stops - end;
        }
    }
    with_runs(layout, runs, layout.width + shift)
}

fn with_runs(layout: &LineLayout, runs: Vec<gpui::ShapedRun>, width: Pixels) -> LineLayout {
    LineLayout {
        font_size: layout.font_size,
        width,
        ascent: layout.ascent,
        descent: layout.descent,
        runs,
        len: layout.len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{FontId, GlyphId, ShapedGlyph, ShapedRun, point, px};

    /// Every character ten pixels wide, one run per `split`.
    fn shaped(text: &str, split: usize) -> LineLayout {
        let glyphs: Vec<ShapedGlyph> = text
            .char_indices()
            .enumerate()
            .map(|(at, (index, _))| ShapedGlyph {
                id: GlyphId(1),
                position: point(px(10. * at as f32), px(0.)),
                index,
                is_emoji: false,
            })
            .collect();
        LineLayout {
            font_size: px(14.),
            width: px(10. * glyphs.len() as f32),
            ascent: px(10.),
            descent: px(4.),
            runs: glyphs
                .chunks(split)
                .map(|glyphs| ShapedRun { font_id: FontId(0), glyphs: glyphs.to_vec() })
                .collect(),
            len: text.len(),
        }
    }

    #[test]
    fn a_tab_reaches_to_the_next_stop() {
        for split in [1, 2, 100] {
            let text = "\t\ta\tbä\tc";
            let line = stretch_tabs(&shaped(text, split), text, px(40.));
            let x = |index| line.x_for_index(index);
            assert_eq!((x(0), x(1), x(2)), (px(0.), px(40.), px(80.)), "two of indentation");
            assert_eq!(x(3), px(90.), "the tab stands after its letter");
            assert_eq!(x(4), px(120.));
            assert_eq!(x(text.find('c').unwrap()), px(160.), "past a letter of two bytes");
            assert_eq!(line.width, px(170.));
            assert_eq!(line.len, text.len());
        }
    }

    #[test]
    fn a_click_lands_on_the_near_side_of_a_tab() {
        let text = "\ta";
        let line = stretch_tabs(&shaped(text, 9), text, px(40.));
        assert_eq!(line.closest_index_for_x(px(5.)), 0);
        assert_eq!(line.closest_index_for_x(px(35.)), 1);
        assert_eq!(line.x_for_index(1), px(40.));
    }

    #[test]
    fn a_tab_at_the_end_or_alone_has_its_width() {
        let line = stretch_tabs(&shaped("\t", 9), "\t", px(40.));
        assert_eq!(line.width, px(40.));
        let line = stretch_tabs(&shaped("abcd\t", 9), "abcd\t", px(40.));
        assert_eq!(line.width, px(80.), "a tab on a stop is a whole one");
    }

    #[test]
    fn expanded_tabs_find_their_way_back() {
        let source = "\tä\tbc";
        let tabs = ExpandedTabs::new(source, 4);
        assert_eq!(tabs.text, "    ä   bc");
        assert_eq!(tabs.source_index(0), 0);
        assert_eq!(tabs.source_index(2), 1, "inside a tab is after it");
        assert_eq!(tabs.source_index(4), 1);
        assert_eq!(tabs.source_index(6), 3, "after a letter of two bytes");
        assert_eq!(tabs.source_index(9), 4);
        assert_eq!(tabs.source_index(99), source.len());
        assert_eq!(tabs.source_chars(4), 1, "one tab of indentation");
        assert_eq!(tabs.source_chars(0), 0);

        let plain = ExpandedTabs::new("  ab", 4);
        assert!(matches!(plain.text, Cow::Borrowed(_)));
        assert_eq!((plain.source_index(3), plain.source_chars(2)), (3, 2));
    }
}
