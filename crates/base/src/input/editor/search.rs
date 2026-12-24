use crate::input::InputModeKind;
use aho_corasick::AhoCorasick;
use gpui::{Context, Pixels, Size, Window, px};
use regex::{Regex, RegexBuilder};
use ropey::Rope;
use std::{ops::Range, rc::Rc};
use sum_tree::Bias;

use super::{BufferPoint, InputBaseState, Replace, RopeExt as _, Search};

/// The longest query, in bytes, that is folded beyond ASCII. Opening the search
/// takes the selection for the query, however long it is. At this length the
/// worst case (one letter over and over, in a megabyte of it) takes 7 ms; at
/// four times the length it took 14 seconds.
const FOLDED_QUERY_MAX: usize = 1024;

/// Stateful, presentation-independent search engine used by text inputs.
#[derive(Debug, Clone)]
pub struct SearchMatcher {
    text: Rope,
    pub query: Option<AhoCorasick>,
    /// The query with Unicode case folding, set only where ASCII folding is not
    /// enough: a case-insensitive query with a letter outside ASCII.
    folded: Option<Regex>,
    whole_word: bool,
    matched_ranges: Rc<Vec<Range<usize>>>,
    current_match_ix: usize,
    replacing: bool,
}

#[derive(Debug, Clone)]
pub struct SearchSession {
    pub open: bool,
    pub replace_mode: bool,
    pub case_insensitive: bool,
    pub whole_word: bool,
    /// How many times the search was asked for: a second Ctrl+F with the panel
    /// open and the caret in the text has the keyboard back in the panel.
    #[doc(hidden)]
    pub opened: usize,
    pub query: String,
    pub replacement: String,
    pub anchor_offset: Option<usize>,
    /// How much of the text's top right corner a floating find bar covers.
    #[doc(hidden)]
    pub covered: Size<Pixels>,
    pub matcher: SearchMatcher,
}

impl Default for SearchSession {
    fn default() -> Self {
        Self {
            open: false,
            replace_mode: false,
            case_insensitive: true,
            whole_word: false,
            opened: 0,
            query: String::new(),
            replacement: String::new(),
            anchor_offset: None,
            covered: Size::default(),
            matcher: SearchMatcher::new(),
        }
    }
}

impl SearchSession {
    pub(crate) fn open(&mut self, replace_mode: bool, replaceable: bool) {
        self.open = true;
        self.opened += 1;
        self.replace_mode = replace_mode && replaceable;
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn update_query(&mut self, query: impl Into<String>, case_insensitive: bool) {
        self.query = query.into();
        self.case_insensitive = case_insensitive;
        self.matcher.update_query(&self.query, case_insensitive);
    }
}

impl<M: InputModeKind> InputBaseState<M> {
    pub fn open_search(&mut self, replace_mode: bool, cx: &mut Context<Self>) {
        if !self.searchable {
            return;
        }
        self.search_session
            .open(replace_mode, self.is_replaceable());
        let selected = self.selected_text().to_string();
        if !selected.is_empty() {
            self.search_session.query = selected;
        }
        self.search_session.anchor_offset = self
            .last_layout
            .as_ref()
            .map(|layout| layout.visible_range_offset.start);
        self.search_session.matcher.update_query(
            &self.search_session.query,
            self.search_session.case_insensitive,
        );
        self.search_session.matcher.update(&self.text);
        if let Some(anchor) = self.search_session.anchor_offset {
            self.search_session.matcher.update_cursor_by_offset(anchor);
        }
        cx.notify();
    }

    pub fn search_session(&self) -> &SearchSession {
        &self.search_session
    }

    #[doc(hidden)]
    pub fn set_search_replace_mode(&mut self, replace_mode: bool, cx: &mut Context<Self>) {
        self.search_session.replace_mode = replace_mode && self.is_replaceable();
        cx.notify();
    }

    /// Returns true if the search panel can replace the matches.
    ///
    /// This is false when the input is not `replaceable`, or when it is
    /// `disabled` or `readonly`.
    pub fn is_replaceable(&self) -> bool {
        self.replaceable && self.is_editable()
    }

    pub fn set_search_query(
        &mut self,
        query: impl Into<String>,
        case_insensitive: bool,
        cx: &mut Context<Self>,
    ) {
        self.search_session.update_query(query, case_insensitive);
        self.search_session.matcher.update(&self.text);
        self.show_nearest_search_match(cx);
    }

    #[doc(hidden)]
    pub fn set_search_covered(&mut self, covered: Size<Pixels>) {
        self.search_session.covered = covered;
    }

    /// Match only what stands as a word of its own.
    pub fn set_search_whole_word(&mut self, whole_word: bool, cx: &mut Context<Self>) {
        self.search_session.whole_word = whole_word;
        self.search_session.matcher.set_whole_word(whole_word);
        self.show_nearest_search_match(cx);
    }

    /// The match nearest to where the search was opened is the current one, and
    /// is brought into view.
    fn show_nearest_search_match(&mut self, cx: &mut Context<Self>) {
        let matcher = &mut self.search_session.matcher;
        if let Some(anchor) = self.search_session.anchor_offset {
            matcher.update_cursor_by_offset(anchor);
        }
        let current = matcher
            .matched_ranges
            .get(matcher.current_match_ix)
            .cloned();
        if let Some(range) = current {
            self.show_search_match(&range, cx);
        }
        cx.notify();
    }

    /// A match that is on screen leaves the text where it is; any other comes
    /// to the middle of it.
    fn show_search_match(&mut self, range: &Range<usize>, cx: &mut Context<Self>) {
        let Some(line_height) = self.line_height() else {
            return;
        };
        let point = self.text.offset_to_point(range.start);
        let folded = self
            .display_map
            .folded_ranges()
            .iter()
            .any(|fold| point.row > fold.start_line && point.row <= fold.end_line);
        let place = self
            .display_map
            .buffer_pos_to_display_pos(BufferPoint::new(point.row, point.column));
        let top = line_height * place.row + self.scroll_handle.offset().y;
        let fits = top >= px(0.) && top + line_height <= self.input_bounds.size.height;
        let covered = self.search_session.covered;
        let behind_the_bar = self.search_session.open
            && top < covered.height
            && self
                .range_to_bounds(range)
                .is_some_and(|at| at.right() > self.input_bounds.right() - covered.width);
        if folded || !fits || behind_the_bar {
            self.scroll_to_center(range.start, cx);
        } else {
            self.scroll_to(range.end, None, cx);
        }
    }

    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        self.search_session.close();
        cx.notify();
    }

    pub fn next_search_match(&mut self, cx: &mut Context<Self>) -> Option<Range<usize>> {
        if !self.search_session.open {
            return self.select_search_match(true, cx);
        }
        let range = self.search_session.matcher.next()?;
        self.show_search_match(&range, cx);
        Some(range)
    }

    pub fn previous_search_match(&mut self, cx: &mut Context<Self>) -> Option<Range<usize>> {
        if !self.search_session.open {
            return self.select_search_match(false, cx);
        }
        let range = self.search_session.matcher.next_back()?;
        self.show_search_match(&range, cx);
        Some(range)
    }

    /// With the panel closed there is no current match to go on from: the next
    /// one is after the caret, and it is selected.
    fn select_search_match(
        &mut self,
        forward: bool,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let selected = self.selected_range();
        let matcher = &mut self.search_session.matcher;
        matcher.update(&self.text);
        let ranges = matcher.matched_ranges();
        let last = ranges.len().checked_sub(1)?;
        let ix = if forward {
            ranges
                .iter()
                .position(|range| range.start >= selected.end)
                .unwrap_or(0)
        } else {
            ranges
                .iter()
                .rposition(|range| range.end <= selected.start)
                .unwrap_or(last)
        };
        matcher.set_current_match_index(ix);
        let range = ranges[ix].clone();
        self.set_selected_range(range.clone(), cx);
        self.show_search_match(&range, cx);
        Some(range)
    }

    pub fn replace_current_search_match(
        &mut self,
        replacement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_replaceable() {
            return false;
        }
        let matcher = &mut self.search_session.matcher;
        let Some(range) = matcher
            .matched_ranges()
            .get(matcher.current_match_index())
            .cloned()
        else {
            return false;
        };
        let next = matcher.peek().unwrap_or_else(|| range.clone());
        if !matcher.has_next_without_wrap() {
            matcher.set_current_match_index(0);
        }
        matcher.begin_replacement();
        let range_utf16 = self.range_to_utf16(&range);
        self.show_search_match(&next, cx);
        self.replace_text_in_range_silent(Some(range_utf16), replacement, window, cx);
        true
    }

    pub fn replace_all_search_matches(
        &mut self,
        replacement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if !self.is_replaceable() {
            return 0;
        }
        let ranges = self.search_session.matcher.matched_ranges();
        if ranges.is_empty() {
            return 0;
        }
        let mut text = self.text.clone();
        for range in ranges.iter().rev() {
            text.replace(range.clone(), replacement);
        }
        self.search_session.matcher.begin_replacement();
        let count = ranges.len();
        // The whole text is written over, and nothing on screen may move: the
        // caret stays between the characters it was between.
        let caret = self.cursor();
        let before = ranges.iter().take_while(|range| range.end <= caret);
        let caret = before.fold(caret, |at, range| {
            (at + replacement.len()).saturating_sub(range.len())
        });
        let scrolled = self.scroll_handle.offset();
        self.replace_text_in_range_silent(
            Some(0..self.range_to_utf16(&(0..self.text.len())).end),
            &text.to_string(),
            window,
            cx,
        );
        let caret = self.text.clip_offset(caret, Bias::Left);
        self.set_selected_range(caret..caret, cx);
        self.deferred_scroll_offset = Some(scrolled);
        count
    }

    pub(super) fn update_search(&mut self, _cx: &mut gpui::App) {
        self.search_session.matcher.update(&self.text);
    }

    pub(super) fn on_action_search(&mut self, _: &Search, _: &mut Window, cx: &mut Context<Self>) {
        if !self.searchable {
            // The key is for whatever this input stands in.
            cx.propagate();
            return;
        }
        self.open_search(false, cx);
    }

    pub(super) fn on_action_replace(
        &mut self,
        _: &Replace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.searchable {
            // The key is for whatever this input stands in.
            cx.propagate();
            return;
        }
        self.open_search(true, cx);
    }
}

impl Default for SearchMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchMatcher {
    pub fn new() -> Self {
        Self {
            text: "".into(),
            query: None,
            folded: None,
            whole_word: false,
            matched_ranges: Rc::new(Vec::new()),
            current_match_ix: 0,
            replacing: false,
        }
    }

    /// Update the source text and recompute matches.
    pub fn update(&mut self, text: &Rope) {
        if self.text.eq(text) {
            self.replacing = false;
            return;
        }
        self.text = text.clone();
        self.update_matches();
    }

    pub fn update_query(&mut self, query: &str, case_insensitive: bool) {
        self.query = (!query.is_empty()).then(|| {
            AhoCorasick::builder()
                .ascii_case_insensitive(case_insensitive)
                .build([query])
                .expect("failed to build input search query")
        });
        // `AhoCorasick` folds ASCII only, so "Ä" did not find "ä". The regex
        // engine folds one letter to one letter (Unicode's simple folding) and
        // answers in the text's own bytes, so a letter whose cases differ in
        // length ("ẞ" and "ß") moves no range.
        let folds = case_insensitive && !query.is_ascii() && query.len() <= FOLDED_QUERY_MAX;
        self.folded = folds
            .then(|| {
                RegexBuilder::new(&regex::escape(query))
                    .case_insensitive(true)
                    .build()
                    .ok()
            })
            .flatten();
        self.update_matches();
    }

    pub fn set_whole_word(&mut self, whole_word: bool) {
        self.whole_word = whole_word;
        self.update_matches();
    }

    pub fn matched_ranges(&self) -> Rc<Vec<Range<usize>>> {
        self.matched_ranges.clone()
    }

    pub fn current_match_index(&self) -> usize {
        self.current_match_ix
    }

    pub fn len(&self) -> usize {
        self.matched_ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.matched_ranges.is_empty()
    }

    pub fn label(&self) -> String {
        if self.is_empty() {
            "0/0".into()
        } else {
            format!("{}/{}", self.current_match_ix + 1, self.len())
        }
    }

    fn peek(&self) -> Option<Range<usize>> {
        self.next_index()
            .and_then(|ix| self.matched_ranges.get(ix).cloned())
    }

    fn has_next_without_wrap(&self) -> bool {
        self.current_match_ix < self.matched_ranges.len().saturating_sub(1)
    }

    pub fn update_cursor_by_offset(&mut self, offset: usize) {
        for (ix, range) in self.matched_ranges.iter().enumerate() {
            self.current_match_ix = ix;
            if range.contains(&offset) || range.end >= offset {
                return;
            }
        }
    }

    /// Preserve the current logical match while a replacement mutates text.
    fn begin_replacement(&mut self) {
        self.replacing = true;
    }

    fn set_current_match_index(&mut self, index: usize) {
        self.current_match_ix = index.min(self.matched_ranges.len().saturating_sub(1));
    }

    fn next_index(&self) -> Option<usize> {
        if self.is_empty() {
            None
        } else if self.has_next_without_wrap() {
            Some(self.current_match_ix + 1)
        } else {
            Some(0)
        }
    }

    fn update_matches(&mut self) {
        let mut ranges = Vec::new();
        if let Some(folded) = &self.folded {
            let text = self.text.to_string();
            ranges.extend(folded.find_iter(&text).map(|found| found.range()));
        } else if let Some(query) = &self.query {
            let text = self.text.to_string();
            ranges.extend(
                query
                    .stream_find_iter(text.as_bytes())
                    .map(|result| result.expect("input search match").range()),
            );
        }
        if self.whole_word {
            ranges.retain(|range| stands_alone(&self.text, range));
        }
        self.matched_ranges = Rc::new(ranges);
        if !self.replacing || self.is_empty() {
            self.current_match_ix = 0;
        } else {
            self.current_match_ix = self.current_match_ix.min(self.len() - 1);
        }
        self.replacing = false;
    }
}

/// Whether no letter, digit or underscore goes on past either end of `range`.
/// An end that is none itself (the brackets of `(x)`) has no word to be part of.
fn stands_alone(text: &Rope, range: &Range<usize>) -> bool {
    let in_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let goes_on =
        |at: usize| in_word(text.chars_at(at).prev()) && in_word(text.chars_at(at).next());
    !goes_on(range.start) && !goes_on(range.end)
}

impl Iterator for SearchMatcher {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Self::Item> {
        let ix = self.next_index()?;
        self.current_match_ix = ix;
        self.matched_ranges.get(ix).cloned()
    }
}

impl DoubleEndedIterator for SearchMatcher {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.is_empty() {
            return None;
        }
        if self.current_match_ix == 0 {
            self.current_match_ix = self.len();
        }
        self.current_match_ix -= 1;
        self.matched_ranges.get(self.current_match_ix).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_navigates_and_preserves_replacement_position() {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from("foo FOO foo"));
        matcher.update_query("foo", true);
        assert_eq!(&*matcher.matched_ranges(), &[0..3, 4..7, 8..11]);
        assert_eq!(matcher.next(), Some(4..7));
        assert_eq!(matcher.next_back(), Some(0..3));

        matcher.set_current_match_index(2);
        matcher.begin_replacement();
        matcher.update(&Rope::from("foo FOO bar"));
        assert_eq!(matcher.current_match_index(), 1);
    }

    #[test]
    fn a_whole_word_is_not_part_of_a_longer_one() {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from("ty\u{f6} ty ty_ (ty) 1ty \u{e4}ty"));
        matcher.update_query("ty", true);
        assert_eq!(matcher.len(), 6);
        matcher.set_whole_word(true);
        assert_eq!(&*matcher.matched_ranges(), &[5..7, 13..15]);
        matcher.update_query("(ty)", true);
        assert_eq!(&*matcher.matched_ranges(), &[12..16]);
        matcher.set_whole_word(false);
        matcher.update_query("ty", true);
        assert_eq!(matcher.len(), 6);
    }

    #[test]
    fn next_wraps_to_start() {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from(".....aaaaa.....aaaaa.....aaaaa"));
        matcher.update_query("aaaaa", false);
        matcher.set_current_match_index(2);
        assert_eq!(matcher.next(), Some(5..10));
    }

    #[test]
    fn replacement_keeps_current_match_index_on_next_match() {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from("foo foo foo"));
        matcher.update_query("foo", true);
        assert_eq!(matcher.label(), "1/3");

        assert!(matcher.has_next_without_wrap());
        matcher.begin_replacement();
        matcher.update(&Rope::from("bar foo foo"));
        assert_eq!(matcher.current_match_index(), 0);
        assert_eq!(matcher.matched_ranges()[0], 4..7);
        assert_eq!(matcher.label(), "1/2");

        matcher.set_current_match_index(1);
        assert!(!matcher.has_next_without_wrap());
        matcher.set_current_match_index(0);
        matcher.begin_replacement();
        matcher.update(&Rope::from("bar foo bar"));
        assert_eq!(matcher.current_match_index(), 0);
        assert_eq!(matcher.matched_ranges()[0], 4..7);
        assert_eq!(matcher.label(), "1/1");
    }

    #[test]
    fn update_matches_clamps_current_match_index_while_replacing() {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from("foo foo foo"));
        matcher.update_query("foo", true);
        matcher.set_current_match_index(2);
        matcher.begin_replacement();

        matcher.update(&Rope::from("foo xoo foo"));

        assert_eq!(matcher.len(), 2);
        assert_eq!(matcher.current_match_index(), 1);
        assert_eq!(matcher.label(), "2/2");
    }

    /// The parts of `text` that `query` finds with the case ignored.
    fn found<'a>(text: &'a str, query: &str) -> Vec<&'a str> {
        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from(text));
        matcher.update_query(query, true);
        let ranges = matcher.matched_ranges();
        ranges.iter().map(|range| &text[range.clone()]).collect()
    }

    #[test]
    fn letters_outside_ascii_match_in_either_case() {
        for (small, capital) in [("ä", "Ä"), ("ö", "Ö"), ("å", "Å"), ("ж", "Ж")] {
            let text = format!("{small} {capital}");
            assert_eq!(found(&text, small), [small, capital]);
            assert_eq!(found(&text, capital), [small, capital]);
        }
        assert_eq!(found("Pöytä PÖYTÄ pöytä", "pÖyTä").len(), 3);

        let mut matcher = SearchMatcher::new();
        matcher.update(&Rope::from("ä Ä"));
        matcher.update_query("ä", false);
        assert_eq!(&*matcher.matched_ranges(), &[0..2]);
    }

    #[test]
    fn a_letter_with_a_mark_is_another_letter() {
        assert_eq!(found("a A ä Ä", "a"), ["a", "A"]);
        assert_eq!(found("a A ä Ä", "ä"), ["ä", "Ä"]);
        assert!(found("poyta", "pöytä").is_empty());
    }

    #[test]
    fn ranges_stay_exact_after_a_dotted_capital_i() {
        // "İ" is two bytes and its full lower case three.
        let text = "İİ Ääni äÄNI";
        assert_eq!(found(text, "ääni"), ["Ääni", "äÄNI"]);
        assert_eq!(found(text, "İ"), ["İ", "İ"]);
    }

    #[test]
    fn ranges_stay_exact_where_the_cases_differ_in_length() {
        // "ẞ" is three bytes and "ß" two.
        let text = "ẞ STRAẞE straße ä";
        assert_eq!(found(text, "straße"), ["STRAẞE", "straße"]);
        assert_eq!(found(text, "ẞ"), ["ẞ", "ẞ", "ß"]);
        assert_eq!(found(text, "Ä"), ["ä"]);
    }

    #[test]
    fn a_query_is_text_and_never_a_pattern() {
        assert_eq!(found("ä.b äxb Ä.B", "ä.b"), ["ä.b", "Ä.B"]);
        assert_eq!(found("(ä|b)* ä", "(Ä|B)*"), ["(ä|b)*"]);
    }

    #[test]
    fn a_query_too_long_to_fold_still_finds_itself() {
        let longest = "ä".repeat(FOLDED_QUERY_MAX / 2);
        assert_eq!(found(&longest, &longest.to_uppercase()).len(), 1);

        let longer = "ä".repeat(FOLDED_QUERY_MAX);
        assert_eq!(found(&longer, &longer).len(), 1);
        assert!(found(&longer, &longer.to_uppercase()).is_empty());
    }
}
