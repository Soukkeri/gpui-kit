use gpui::Corners;
use std::{
    ops::Range,
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui::{
    App, BorderStyle, Bounds, ClickEvent, CursorStyle, Edges, Element, ElementId, GlobalElementId,
    Half, HighlightStyle, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId,
    MouseButton, MouseClickEvent, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    SharedString, StyledText, TextLayout, TextRun, Window, point, px, quad, size,
};

use crate::{
    ActiveTheme,
    global_state::UiGlobalState,
    input::Selection,
    text::TextViewMultiClickKind,
    text::node::LinkMark,
    text::selection::word_range_at,
    text::text_view::{LinkClickHandlerFn, handle_link_click},
};

/// A inline element used to render a inline text and support selectable.
///
/// All text in TextView (including the CodeBlock) used this for text rendering.
pub(super) struct Inline {
    id: ElementId,
    /// The source text: every offset in `links`, `highlights`, `code` and
    /// the selection indexes this.
    text: SharedString,
    /// The text that is laid out: `text` with the code chips' pads.
    display: SharedString,
    pads: PadMap,
    code: InlineCode,
    font_size: Pixels,
    links: Rc<Vec<(Range<usize>, LinkMark)>>,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    styled_text: StyledText,
    link_click_handler: Option<Arc<LinkClickHandlerFn>>,

    state: Arc<Mutex<InlineState>>,
}

/// The inline code inside an [`Inline`], and how it is drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct InlineCode {
    /// Byte ranges of the code in the source text.
    pub(super) ranges: Vec<Range<usize>>,
    /// The code's font family, `None` keeps the run's own.
    pub(super) font_family: Option<SharedString>,
    /// The chip's ground and corner radius, when code is drawn as a chip.
    pub(super) chip: Option<(Hsla, Pixels)>,
}

/// A chip is this many ems tall, centred on the line: the code's glyph box
/// with a little air, and short of a 1.5 line height so two chips on
/// consecutive lines never touch.
const CHIP_HEIGHT_EM: f32 = 1.4;

/// The glyph laid out on each side of a chip. A narrow no-break space: GPUI's
/// line wrapper treats it as part of the word, so a pad never wraps away
/// from its code.
const PAD: &str = "\u{202F}";

/// The columns between two tab stops of a code block.
const CODE_TAB_SIZE: usize = 4;

/// Where the display-only pads sit, as source offsets: a pad is laid out
/// before the source character at each offset (or at the end, for the text's
/// length). Sorted, and an offset may repeat.
#[derive(Clone, Debug, PartialEq)]
struct PadMap {
    at: Vec<usize>,
    /// What one pad is.
    pad: &'static str,
}

impl Default for PadMap {
    fn default() -> Self {
        Self {
            at: Vec::new(),
            pad: PAD,
        }
    }
}

impl PadMap {
    /// A pad on each side of every range.
    fn around(ranges: &[Range<usize>]) -> Self {
        let mut at: Vec<usize> = ranges.iter().flat_map(|r| [r.start, r.end]).collect();
        at.sort_unstable();
        Self { at, pad: PAD }
    }

    /// Spaces in front of every tab, so that it reaches to its stop. The tab
    /// itself is shown as the last of them: many fonts give it no width, and
    /// code indented with tabs lost its indentation. Copied text keeps the tab.
    fn tabs(text: &str) -> Self {
        let mut at = Vec::new();
        let mut column = 0;
        for (ix, c) in text.char_indices() {
            match c {
                '\n' => column = 0,
                '\t' => {
                    let reach = CODE_TAB_SIZE - column % CODE_TAB_SIZE;
                    at.extend(std::iter::repeat_n(ix, reach - 1));
                    column += reach;
                }
                _ => column += 1,
            }
        }
        Self { at, pad: " " }
    }

    fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    fn display_text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len() + self.at.len() * self.pad.len());
        let mut last = 0;
        for &p in &self.at {
            out.push_str(&text[last..p]);
            out.push_str(self.pad);
            last = p;
        }
        out.push_str(&text[last..]);
        out
    }

    /// The display offset of the source character at `ix`.
    fn to_display(&self, ix: usize) -> usize {
        ix + self.pad.len() * self.at.partition_point(|&p| p <= ix)
    }

    /// The source offset of display offset `ix`; inside a pad, the character
    /// the pad stands before.
    fn to_source(&self, ix: usize) -> usize {
        let mut shift = 0;
        for &p in &self.at {
            let pad_start = p + shift;
            if ix < pad_start {
                break;
            }
            if ix < pad_start + self.pad.len() {
                return p;
            }
            shift += self.pad.len();
        }
        ix - shift
    }

    /// The display range a chip covers: the code and its two pads.
    fn chip_range(&self, range: &Range<usize>) -> Range<usize> {
        let before = self.at.partition_point(|&p| p < range.start);
        let through = self.at.partition_point(|&p| p < range.end);
        range.start + self.pad.len() * before..range.end + self.pad.len() * (through + 1)
    }

    /// `runs` over the source text, turned into runs over the display text by
    /// laying a `pad` run in at every pad.
    fn insert_pads(&self, runs: Vec<TextRun>, pad: &TextRun) -> Vec<TextRun> {
        let mut out = Vec::with_capacity(runs.len() + self.at.len() * 2);
        let mut pads = self.at.iter().peekable();
        let mut start = 0;
        for run in split_runs(runs, &self.at) {
            while pads.next_if(|&&p| p <= start).is_some() {
                out.push(pad.clone());
            }
            start += run.len;
            out.push(run);
        }
        out.extend(pads.map(|_| pad.clone()));
        out
    }
}

/// Splits `runs` so that a run boundary falls at every offset in `cuts`
/// (sorted).
fn split_runs(runs: Vec<TextRun>, cuts: &[usize]) -> Vec<TextRun> {
    let mut out = Vec::with_capacity(runs.len() + cuts.len());
    let mut cuts = cuts.iter().copied().peekable();
    let mut start = 0;
    for run in runs {
        let end = start + run.len;
        let mut at = start;
        while let Some(&cut) = cuts.peek() {
            if cut >= end {
                break;
            }
            if cut > at {
                out.push(TextRun {
                    len: cut - at,
                    ..run.clone()
                });
                at = cut;
            }
            cuts.next();
        }
        out.push(TextRun {
            len: end - at,
            ..run
        });
        start = end;
    }
    out
}

/// Sets `family` on every run inside one of `ranges` (sorted, disjoint).
fn with_font_family(
    runs: Vec<TextRun>,
    ranges: &[Range<usize>],
    family: &SharedString,
) -> Vec<TextRun> {
    let cuts: Vec<usize> = ranges.iter().flat_map(|r| [r.start, r.end]).collect();
    let mut start = 0;
    split_runs(runs, &cuts)
        .into_iter()
        .map(|mut run| {
            let end = start + run.len;
            if ranges.iter().any(|r| r.start <= start && end <= r.end) {
                run.font.family = family.clone();
            }
            start = end;
            run
        })
        .collect()
}

/// One box per visual line that `range` of the laid-out text touches.
fn line_spans(text: &str, range: Range<usize>, layout: &TextLayout) -> Vec<Bounds<Pixels>> {
    let line_height = layout.line_height();
    let mut spans: Vec<Bounds<Pixels>> = Vec::new();
    let mut ix = range.start;
    for c in text[range].chars() {
        let next = ix + c.len_utf8();
        if let Some(pos) = layout.position_for_index(ix) {
            let right = layout
                .position_for_index(next)
                .filter(|next| next.y == pos.y)
                .map_or(pos.x + line_height.half(), |next| next.x);
            let char_bounds = Bounds::from_corners(pos, point(right, pos.y + line_height));
            match spans.last_mut() {
                Some(last) if last.origin.y == pos.y => *last = last.union(&char_bounds),
                _ => spans.push(char_bounds),
            }
        }
        ix = next;
    }
    spans
}

/// The inline text state, used RefCell to keep the selection state.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct InlineState {
    hovered_index: Option<usize>,
    /// The text that actually rendering, matched with selection.
    pub(super) text: SharedString,
    pub(super) selection: Option<Selection>,
}

impl InlineState {
    /// Save actually rendered text for selected text to use.
    pub(crate) fn set_text(&mut self, text: SharedString) {
        self.text = text;
    }
}

impl Inline {
    pub(super) fn new(
        id: impl Into<ElementId>,
        state: Arc<Mutex<InlineState>>,
        links: Vec<(Range<usize>, LinkMark)>,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        link_click_handler: Option<Arc<LinkClickHandlerFn>>,
    ) -> Self {
        let text = state
            .lock()
            .map(|state| state.text.clone())
            .unwrap_or_default();

        Self {
            id: id.into(),
            links: Rc::new(links),
            highlights,
            text: text.clone(),
            display: text.clone(),
            pads: PadMap::default(),
            code: InlineCode::default(),
            font_size: px(0.),
            styled_text: StyledText::new(text),
            link_click_handler,
            state,
        }
    }

    /// Set the inline code inside this text and how it is drawn.
    pub(super) fn code(mut self, code: InlineCode) -> Self {
        if code.chip.is_some() && !code.ranges.is_empty() {
            self.pads = PadMap::around(&code.ranges);
            self.display = self.pads.display_text(&self.text).into();
        }
        self.code = code;
        self
    }

    /// Lay the text out with its tabs reaching to their stops, as code is.
    pub(super) fn expand_tabs(mut self) -> Self {
        if self.text.contains('\t') {
            self.pads = PadMap::tabs(&self.text);
            self.display = self.pads.display_text(&self.text).replace('\t', " ").into();
        }
        self
    }

    /// Paint the code chips' grounds, under the glyphs.
    fn paint_chips(&self, layout: &TextLayout, window: &mut Window) {
        let Some((color, radius)) = self.code.chip else {
            return;
        };
        let line_height = layout.line_height();
        let height = (self.font_size * CHIP_HEIGHT_EM).min(line_height);
        let inset = (line_height - height).half();
        for range in &self.code.ranges {
            let range = self.pads.chip_range(range);
            for span in line_spans(&self.display, range, layout) {
                window.paint_quad(quad(
                    Bounds::new(
                        point(span.left(), span.top() + inset),
                        size(span.size.width, height),
                    ),
                    radius,
                    color,
                    Edges::default(),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
            }
        }
    }

    /// Get link at given mouse position.
    fn link_for_position(
        layout: &TextLayout,
        pads: &PadMap,
        links: &Vec<(Range<usize>, LinkMark)>,
        position: Point<Pixels>,
    ) -> Option<LinkMark> {
        let offset = pads.to_source(layout.index_for_position(position).ok()?);
        for (range, link) in links.iter() {
            if range.contains(&offset) {
                return Some(link.clone());
            }
        }

        None
    }

    /// Paint selected bounds for debug.
    #[allow(unused)]
    fn paint_selected_bounds(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        window.paint_quad(gpui::PaintQuad {
            bounds,
            background: cx.theme().blue.alpha(0.01).into(),
            corner_radii: Corners::default(),
            border_color: gpui::transparent_black(),
            border_style: BorderStyle::default(),
            border_widths: gpui::Edges::all(px(0.)),
        });
    }

    fn layout_selections(
        &self,
        text_layout: &TextLayout,
        bounds: &Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> (bool, bool, Option<Selection>) {
        let Some(text_view_state) = UiGlobalState::global(cx).text_view_state() else {
            return (false, false, None);
        };

        let text_view_state = text_view_state.read(cx);
        let is_selectable = text_view_state.is_selectable();
        if !is_selectable {
            return (false, false, None);
        }

        if text_view_state.is_all_selected() {
            return (is_selectable, true, Some((0..self.text.len()).into()));
        }

        if let Some(selection) = text_view_state.multi_click_selection() {
            return (
                is_selectable,
                true,
                selection_for_multi_click(
                    &self.text,
                    &self.pads,
                    text_layout,
                    *bounds,
                    selection.pos,
                    selection.kind,
                )
                .map(Selection::from),
            );
        }

        let Some((selection_start, selection_end)) = text_view_state.selection_points(cx) else {
            return (is_selectable, false, None);
        };
        let line_height = window.line_height();

        // Use for debug selection bounds
        // self.paint_selected_bounds(Bounds::from_corners(selection_start, selection_end), window, cx);

        // NOTE: the selection is computed purely from the geometric band
        // (`selection_start`..`selection_end`), NOT from what is currently
        // visible. Every glyph of a *painted* element is laid out (its
        // `position_for_index` is valid) even when it is scrolled out of, or
        // clipped by, an ancestor's viewport — the content mask only clips the
        // painted pixels. Because the copied text is derived from
        // `InlineState.selection`, gating the selection on `content_mask` here
        // used to drop scrolled-out-but-selected glyphs, so a selection taller
        // than the viewport (e.g. a long chat message, or a drag with
        // auto-scroll) copied only the portion that happened to be on screen.
        //
        // This does not resurrect the #2156 clipped-hit-testing behavior: a
        // selection can only START on visible text (window selection resolves
        // endpoints with hitbox hover testing against visible Inline bounds),
        // so the band's endpoints are always anchored to on-screen text.
        // Content that is merely `overflow_hidden`
        // (not scrolled) lies outside that band and is still excluded, while
        // the highlight quads painted for off-screen glyphs are clipped away by
        // GPUI's content mask as before.
        let mut selection: Option<Selection> = None;
        let mut offset = 0;
        let mut chars = self.text.chars().peekable();
        while let Some(c) = chars.next() {
            let Some(pos) = text_layout.position_for_index(self.pads.to_display(offset)) else {
                offset += c.len_utf8();
                continue;
            };

            let next_offset = offset + c.len_utf8();
            let mut char_width = line_height.half();
            if let Some(next_pos) = text_layout.position_for_index(self.pads.to_display(next_offset))
            {
                if next_pos.y == pos.y {
                    char_width = next_pos.x - pos.x;
                }
            }

            if point_in_text_selection(pos, char_width, selection_start, selection_end, line_height)
            {
                if selection.is_none() {
                    selection = Some((offset..offset).into());
                }

                if let Some(selection) = selection.as_mut() {
                    selection.end = next_offset;
                }
            }

            offset = next_offset;
        }

        (true, true, selection)
    }

    fn text_line_bounds(
        &self,
        text_layout: &TextLayout,
        line_height: Pixels,
        mask_bounds: Bounds<Pixels>,
    ) -> Vec<Bounds<Pixels>> {
        let mut line_bounds = Vec::new();
        let mut current_line_y = None;
        let mut current_bounds: Option<Bounds<Pixels>> = None;
        let mut offset = 0;

        for c in self.text.chars() {
            let next_offset = offset + c.len_utf8();
            let Some(pos) = text_layout.position_for_index(self.pads.to_display(offset)) else {
                offset = next_offset;
                continue;
            };

            let mut char_width = line_height.half();
            if let Some(next_pos) = text_layout.position_for_index(self.pads.to_display(next_offset))
            {
                if next_pos.y == pos.y {
                    char_width = next_pos.x - pos.x;
                }
            }

            let bounds = Bounds::from_corners(pos, point(pos.x + char_width, pos.y + line_height))
                .intersect(&mask_bounds);
            if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
                if current_line_y == Some(pos.y) {
                    if let Some(current) = current_bounds.as_mut() {
                        *current = current.union(&bounds);
                    }
                } else {
                    if let Some(current) = current_bounds.take() {
                        line_bounds.push(current);
                    }
                    current_line_y = Some(pos.y);
                    current_bounds = Some(bounds);
                }
            }

            offset = next_offset;
        }

        if let Some(current) = current_bounds {
            line_bounds.push(current);
        }

        line_bounds
    }

    /// Paint the selection background.
    fn paint_selection(
        selection: &Selection,
        pads: &PadMap,
        text_layout: &TextLayout,
        bounds: &Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut start = pads.to_display(selection.start);
        let mut end = pads.to_display(selection.end);
        if end < start {
            std::mem::swap(&mut start, &mut end);
        }
        let Some(start_position) = text_layout.position_for_index(start) else {
            return;
        };
        let Some(end_position) = text_layout.position_for_index(end) else {
            return;
        };

        let line_height = text_layout.line_height();
        if start_position.y == end_position.y {
            window.paint_quad(quad(
                Bounds::from_corners(
                    start_position,
                    point(end_position.x, end_position.y + line_height),
                ),
                px(0.),
                cx.theme().selection,
                Edges::default(),
                gpui::transparent_black(),
                BorderStyle::default(),
            ));
        } else {
            window.paint_quad(quad(
                Bounds::from_corners(
                    start_position,
                    point(bounds.right(), start_position.y + line_height),
                ),
                px(0.),
                cx.theme().selection,
                Edges::default(),
                gpui::transparent_black(),
                BorderStyle::default(),
            ));

            if end_position.y > start_position.y + line_height {
                window.paint_quad(quad(
                    Bounds::from_corners(
                        point(bounds.left(), start_position.y + line_height),
                        point(bounds.right(), end_position.y),
                    ),
                    px(0.),
                    cx.theme().selection,
                    Edges::default(),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
            }

            window.paint_quad(quad(
                Bounds::from_corners(
                    point(bounds.left(), end_position.y),
                    point(end_position.x, end_position.y + line_height),
                ),
                px(0.),
                cx.theme().selection,
                Edges::default(),
                gpui::transparent_black(),
                BorderStyle::default(),
            ));
        }
    }
}

impl IntoElement for Inline {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Inline {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_element_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text_style = window.text_style();
        self.font_size = text_style.font_size.to_pixels(window.rem_size());

        let mut runs = Vec::new();
        let mut ix = 0;
        for (range, highlight) in self.highlights.iter() {
            if ix < range.start {
                runs.push(text_style.clone().to_run(range.start - ix));
            }
            runs.push(text_style.clone().highlight(*highlight).to_run(range.len()));
            ix = range.end;
        }
        if ix < self.text.len() {
            runs.push(text_style.to_run(self.text.len() - ix));
        }
        if let Some(family) = &self.code.font_family {
            runs = with_font_family(runs, &self.code.ranges, family);
        }
        if !self.pads.is_empty() {
            let pad = text_style.to_run(self.pads.pad.len());
            runs = self.pads.insert_pads(runs, &pad);
        }

        self.styled_text = StyledText::new(self.display.clone()).with_runs(runs);
        let (layout_id, _) =
            self.styled_text
                .request_layout(global_element_id, inspector_id, window, cx);

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled_text
            .prepaint(id, inspector_id, bounds, &mut (), window, cx);

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        hitbox
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let current_view = window.current_view();
        let hitbox = prepaint;
        let Ok(mut state) = self.state.lock() else {
            return;
        };

        let text_layout = self.styled_text.layout().clone();
        self.paint_chips(&text_layout, window);
        self.styled_text
            .paint(global_id, None, bounds, &mut (), &mut (), window, cx);

        // layout selections
        let (is_selectable, is_selection, selection) =
            self.layout_selections(&text_layout, &bounds, window, cx);

        state.selection = selection;

        if is_selection || is_selectable {
            window.set_cursor_style(CursorStyle::IBeam, &hitbox);
        }

        // link cursor pointer
        let mouse_position = window.mouse_position();
        if let Some(_) =
            Self::link_for_position(&text_layout, &self.pads, &self.links, mouse_position)
        {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
        }

        if let Some(selection) = &state.selection {
            Self::paint_selection(selection, &self.pads, &text_layout, &bounds, window, cx);
        }

        if is_selectable {
            if let Some(text_view_state) = UiGlobalState::global(cx).text_view_state().cloned() {
                let text_bounds = self.text_line_bounds(
                    &text_layout,
                    text_layout.line_height(),
                    window.content_mask().bounds,
                );
                text_view_state.update(cx, |state, _| {
                    state.selection_adapter.register_inline(text_bounds);
                });
            }

            window.on_mouse_event({
                let hitbox = hitbox.clone();
                let text_layout = text_layout.clone();
                let inline_state = self.state.clone();
                let text = self.text.clone();
                let pads = self.pads.clone();
                let text_view_state = UiGlobalState::global(cx).text_view_state().cloned();
                move |event: &MouseDownEvent, phase, window, cx| {
                    if !phase.bubble()
                        || !hitbox.is_hovered(window)
                        || event.button != MouseButton::Left
                    {
                        return;
                    }

                    let kind = match event.click_count {
                        2 => TextViewMultiClickKind::Word,
                        3 => TextViewMultiClickKind::Paragraph,
                        _ => return,
                    };

                    let Some(range) = selection_for_multi_click(
                        &text,
                        &pads,
                        &text_layout,
                        hitbox.bounds,
                        event.position,
                        kind,
                    ) else {
                        return;
                    };

                    let selected_text = text[range.clone()].to_string();

                    // This renderer owns multi-click selection. Prevent the
                    // window selection layer from handling the same press.
                    gpui_base::GlobalState::suppress_text_selection(cx);

                    if let Ok(mut inline_state) = inline_state.lock() {
                        inline_state.selection = Some(range.into());
                    }
                    if let Some(text_view_state) = &text_view_state {
                        text_view_state.update(cx, |state, cx| {
                            state.set_multi_click_selection(
                                event.position,
                                kind,
                                selected_text,
                                cx,
                            );
                        });
                    }
                    cx.notify(current_view);
                }
            });
        }

        // mouse move, update hovered link
        window.on_mouse_event({
            let hitbox = hitbox.clone();
            let text_layout = text_layout.clone();
            let mut hovered_index = state.hovered_index;
            move |event: &MouseMoveEvent, phase, window, cx| {
                if !phase.bubble() || !hitbox.is_hovered(window) {
                    return;
                }

                let current = hovered_index;
                let updated = text_layout.index_for_position(event.position).ok();
                //  notify update when hovering over different links
                if current != updated {
                    hovered_index = updated;
                    cx.notify(current_view);
                }
            }
        });

        if !is_selection {
            // click to open link
            window.on_mouse_event({
                let links = self.links.clone();
                let pads = self.pads.clone();
                let text_layout = text_layout.clone();
                let hitbox = hitbox.clone();
                let text_view_state = UiGlobalState::global(cx).text_view_state().cloned();
                let link_click_handler = self.link_click_handler.clone();

                move |event: &MouseUpEvent, phase, window, cx| {
                    if !phase.bubble() || !hitbox.is_hovered(window) {
                        return;
                    }
                    if text_view_state
                        .as_ref()
                        .is_some_and(|state| state.read(cx).has_selection(cx))
                    {
                        return;
                    }

                    if let Some(link) =
                        Self::link_for_position(&text_layout, &pads, &links, event.position)
                    {
                        gpui_base::TextSelection::end(window, cx);
                        cx.stop_propagation();
                        let click = ClickEvent::Mouse(MouseClickEvent {
                            down: MouseDownEvent {
                                button: event.button,
                                position: event.position,
                                modifiers: event.modifiers,
                                click_count: event.click_count,
                                first_mouse: false,
                            },
                            up: event.clone(),
                        });
                        handle_link_click(&link_click_handler, link.url, click, window, cx);
                    }
                }
            });
        }
    }
}

fn selection_for_multi_click(
    text: &str,
    pads: &PadMap,
    text_layout: &TextLayout,
    bounds: Bounds<Pixels>,
    pos: Point<Pixels>,
    kind: TextViewMultiClickKind,
) -> Option<std::ops::Range<usize>> {
    if !bounds.contains(&pos) {
        return None;
    }

    let offset = pads.to_source(text_layout.index_for_position(pos).ok()?);

    match kind {
        TextViewMultiClickKind::Word => word_range_at(text, offset),
        // Known limitation: a paragraph maps to a single Inline run here. When a
        // paragraph embeds an inline image it is split into multiple Inline runs,
        // so triple-click only selects the run on the clicked side of the image.
        TextViewMultiClickKind::Paragraph => (!text.is_empty()).then_some(0..text.len()),
    }
}

/// Check if a `pos` is within a `bounds`, considering multi-line selections.
fn point_in_text_selection(
    pos: Point<Pixels>,
    char_width: Pixels,
    selection_start: Point<Pixels>,
    selection_end: Point<Pixels>,
    line_height: Pixels,
) -> bool {
    let point_in_line = |point: Point<Pixels>| point.y >= pos.y && point.y < pos.y + line_height;
    let top = selection_start.y.min(selection_end.y);
    let bottom = selection_start.y.max(selection_end.y);
    let x = pos.x + char_width.half();

    // Out of the vertical bounds
    if pos.y + line_height <= top || pos.y > bottom {
        return false;
    }

    // Treat the selection as single-line when both drag points fall within the
    // same rendered line, even if their y coordinates differ inside that line.
    if point_in_line(selection_start) && point_in_line(selection_end) {
        let left = selection_start.x.min(selection_end.x);
        let right = selection_start.x.max(selection_end.x);
        return x >= left && x <= right;
    }

    let (top_point, bottom_point) = if selection_start.y < selection_end.y {
        (selection_start, selection_end)
    } else {
        (selection_end, selection_start)
    };
    let is_top_line = point_in_line(top_point);
    let is_bottom_line = point_in_line(bottom_point);

    if is_top_line {
        return x >= top_point.x;
    } else if is_bottom_line {
        return x <= bottom_point.x;
    } else {
        return true;
    }
}

#[cfg(test)]
mod tests {
    use super::{PAD, PadMap, point_in_text_selection, split_runs, with_font_family};
    use gpui::{Hsla, SharedString, TextRun, font, point, px};

    fn run(len: usize) -> TextRun {
        TextRun {
            len,
            font: font("Body"),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }
    }

    fn lens(runs: &[TextRun]) -> Vec<usize> {
        runs.iter().map(|run| run.len).collect()
    }

    #[test]
    fn pads_sit_on_each_side_of_the_code_and_map_both_ways() {
        // "use `x` here": the code is `x` at 4..5.
        let text = "use x here";
        let pads = PadMap::around(&[4..5]);
        let display = pads.display_text(text);
        assert_eq!(display, format!("use {PAD}x{PAD} here"));

        // Every source character keeps its own glyph in the display text.
        for (ix, c) in text.char_indices() {
            let at = pads.to_display(ix);
            assert_eq!(display[at..].chars().next(), Some(c), "char {ix}");
            assert_eq!(pads.to_source(at), ix, "round trip {ix}");
        }
        assert_eq!(pads.to_display(text.len()), display.len());

        // A point inside a pad is the character the pad stands before.
        assert_eq!(pads.to_source(4 + 1), 4);
        assert_eq!(pads.to_source(4 + PAD.len() + 1 + 1), 5);

        // The chip covers the pads and the code, nothing else.
        let chip = pads.chip_range(&(4..5));
        assert_eq!(&display[chip], format!("{PAD}x{PAD}"));
    }

    #[test]
    fn pads_hold_for_code_at_both_ends_and_several_spans() {
        let text = "ab cd";
        let pads = PadMap::around(&[0..2, 3..5]);
        let display = pads.display_text(text);
        assert_eq!(display, format!("{PAD}ab{PAD} {PAD}cd{PAD}"));
        assert_eq!(&display[pads.chip_range(&(0..2))], format!("{PAD}ab{PAD}"));
        assert_eq!(&display[pads.chip_range(&(3..5))], format!("{PAD}cd{PAD}"));
        for (ix, _) in text.char_indices() {
            assert_eq!(pads.to_source(pads.to_display(ix)), ix);
        }
    }

    #[test]
    fn a_tab_in_code_reaches_to_its_stop_and_maps_both_ways() {
        let text = "\tif x {\n\t\ty\n}\nab\tc";
        let pads = PadMap::tabs(text);
        let display = pads.display_text(text).replace('\t', " ");
        assert_eq!(display, "    if x {\n        y\n}\nab  c");
        for (ix, c) in text.char_indices() {
            let at = pads.to_display(ix);
            let shown = if c == '\t' { ' ' } else { c };
            assert_eq!(display[at..].chars().next(), Some(shown), "char {ix}");
            assert_eq!(pads.to_source(at), ix, "round trip {ix}");
        }
        assert_eq!(pads.to_source(2), 0, "inside a tab is the tab");

        let runs = pads.insert_pads(vec![run(text.len())], &run(1));
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), display.len());
        assert!(PadMap::tabs("no tabs\nhere").is_empty());
    }

    #[test]
    fn runs_split_at_every_cut_and_keep_their_total() {
        let runs = split_runs(vec![run(4), run(6)], &[0, 2, 4, 7, 10]);
        assert_eq!(lens(&runs), vec![2, 2, 3, 3]);
    }

    #[test]
    fn the_code_font_lands_on_the_code_runs_only() {
        let family = SharedString::from("Mono");
        let runs = with_font_family(vec![run(10)], &[4..5], &family);
        assert_eq!(lens(&runs), vec![4, 1, 5]);
        let families: Vec<&str> = runs.iter().map(|run| run.font.family.as_ref()).collect();
        assert_eq!(families, vec!["Body", "Mono", "Body"]);
    }

    #[test]
    fn pad_runs_cover_the_display_text() {
        let text = "use x here";
        let pads = PadMap::around(&[4..5]);
        let pad = run(PAD.len());
        let runs = pads.insert_pads(vec![run(text.len())], &pad);
        assert_eq!(lens(&runs), vec![4, PAD.len(), 1, PAD.len(), 5]);
        let total: usize = runs.iter().map(|run| run.len).sum();
        assert_eq!(total, pads.display_text(text).len());

        // A pad at the very end is laid in after the last run.
        let pads = PadMap::around(&[3..5]);
        let runs = pads.insert_pads(vec![run(5)], &pad);
        assert_eq!(lens(&runs), vec![3, PAD.len(), 2, PAD.len()]);
    }

    #[test]
    fn test_point_in_text_selection() {
        let line_height = px(20.);
        let char_width = px(10.);
        let start = point(px(50.), px(50.));
        let end = point(px(150.), px(150.));

        // First line but haft line height, true
        // | p --------|
        // | selection |
        // |-----------|
        assert!(point_in_text_selection(
            point(px(50.), px(40.)),
            char_width,
            start,
            end,
            line_height
        ));

        // First line in selection, true
        // | p --------|
        // | selection |
        // |-----------|
        assert!(point_in_text_selection(
            point(px(50.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        // First line, but left out of selection, false
        // p |-----------|
        //   | selection |
        //   |-----------|
        assert!(!point_in_text_selection(
            point(px(40.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        // First line but right out of selection, true
        // |-----------| p
        // | selection |
        // |-----------|
        assert!(point_in_text_selection(
            point(px(160.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));

        // Middle line in selection, true
        // |-----------|
        // |     p     |
        // |-----------|
        assert!(point_in_text_selection(
            point(px(100.), px(70.)),
            char_width,
            start,
            end,
            line_height
        ));
        // Middle line, but left out of selection, true
        //   |-----------|
        // p | selection |
        //   |-----------|
        assert!(point_in_text_selection(
            point(px(40.), px(70.)),
            char_width,
            start,
            end,
            line_height
        ));
        // Middle line, but right out of selection, true
        // |-----------|
        // | selection | p
        // |-----------|
        assert!(point_in_text_selection(
            point(px(160.), px(70.)),
            char_width,
            start,
            end,
            line_height
        ));

        // Last line in selection, true
        // |-----------|
        // | selection |
        // |------- p -|
        assert!(point_in_text_selection(
            point(px(100.), px(140.)),
            char_width,
            start,
            end,
            line_height
        ));
        // Last line, but left out of selection, true
        //
        //   |-----------|
        //   | selection |
        // p |-----------|
        assert!(point_in_text_selection(
            point(px(40.), px(140.)),
            char_width,
            start,
            end,
            line_height
        ));
        // Last line, but right out of selection, false
        // |-----------|
        // | selection |
        // |-----------| p
        assert!(!point_in_text_selection(
            point(px(160.), px(140.)),
            char_width,
            start,
            end,
            line_height
        ));

        // Out of vertical bounds (top), false
        //       p
        // |-----------|
        // | selection |
        // |-----------|
        assert!(!point_in_text_selection(
            point(px(100.), px(20.)),
            char_width,
            start,
            end,
            line_height
        ));
        // Out of vertical bounds (bottom), false
        // |-----------|
        // | selection |
        // |-----------|
        //       p
        assert!(!point_in_text_selection(
            point(px(100.), px(160.)),
            char_width,
            start,
            end,
            line_height
        ));
    }

    #[test]
    fn test_point_in_text_selection_reversed_drag_direction() {
        let line_height = px(20.);
        let char_width = px(10.);

        // Mouse down on lower line then drag upward to x=150.
        // Top line should follow current mouse x, bottom line should keep anchor x.
        let start = point(px(80.), px(150.));
        let end = point(px(150.), px(50.));

        // On top line, selection starts from top cursor x (150), so x=140 should be excluded.
        assert!(!point_in_text_selection(
            point(px(140.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(point_in_text_selection(
            point(px(150.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));

        // On bottom line, selection ends at anchor x (80), so x=90 should be excluded.
        assert!(point_in_text_selection(
            point(px(75.), px(140.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(!point_in_text_selection(
            point(px(80.), px(140.)),
            char_width,
            start,
            end,
            line_height
        ));
    }

    #[test]
    fn test_point_in_text_selection_same_visual_line_with_different_y() {
        let line_height = px(20.);
        let char_width = px(10.);
        let start = point(px(100.), px(55.));
        let end = point(px(60.), px(58.));

        assert!(!point_in_text_selection(
            point(px(40.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(point_in_text_selection(
            point(px(70.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(!point_in_text_selection(
            point(px(110.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
    }

    #[test]
    fn test_point_in_text_selection_same_visual_line_with_reversed_y() {
        let line_height = px(20.);
        let char_width = px(10.);
        let start = point(px(60.), px(58.));
        let end = point(px(100.), px(55.));

        assert!(!point_in_text_selection(
            point(px(40.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(point_in_text_selection(
            point(px(70.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
        assert!(!point_in_text_selection(
            point(px(110.), px(50.)),
            char_width,
            start,
            end,
            line_height
        ));
    }
}
