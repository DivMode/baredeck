//! A single-line text field, for plugin settings and installing plugins.
//!
//! Adapted from GPUI's own example, `examples/input.rs` in gpui 0.2.2,
//! copyright 2022 - 2025 Zed Industries, Inc., licensed under the Apache
//! License 2.0 (LICENSES/gpui.txt). Kept: typing, IME composition through
//! `EntityInputHandler`, selection by keyboard and mouse, cut, copy and paste,
//! backspace and delete, and left, right, home and end. Changed: the cursor
//! moves by character rather than by grapheme, so the field needs no
//! `unicode-segmentation` (an address is ASCII); it says when its text
//! changes; it is drawn in BareDeck's colours; and a composed selection is
//! counted within the composed text and placed from the start of the
//! replaced range (`composed_selection`).

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div,
    fill, point, prelude::*, px, relative, rgb, rgba, size,
};

use super::ui::{ACCENT, EDGE, FRAME, MUTED, TEXT};

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        Confirm,
    ]
);

const CONTEXT: &str = "TextInput";

/// The field's keys, bound once for the app. `secondary` is Cmd on macOS and
/// Ctrl elsewhere.
pub fn bindings() -> Vec<KeyBinding> {
    let context = Some(CONTEXT);
    vec![
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("secondary-a", SelectAll, context),
        KeyBinding::new("secondary-v", Paste, context),
        KeyBinding::new("secondary-c", Copy, context),
        KeyBinding::new("secondary-x", Cut, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("enter", Confirm, context),
    ]
}

/// Sent after every change made by typing, pasting, cutting or deleting.
pub struct Changed;

/// Sent when Return is pressed in the field.
pub struct Confirmed;

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

impl EventEmitter<Changed> for TextInput {}
impl EventEmitter<Confirmed> for TextInput {}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: SharedString::default(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    /// Replaces the text, with the cursor at its end, without `Changed`.
    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let text = text.into();
        if text == self.content {
            return;
        }
        self.content = text;
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        cx.notify();
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace(['\r', '\n'], ""), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn confirm(&mut self, _: &Confirm, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(Confirmed);
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        utf8_offset(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content[..offset]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content[offset..]
            .chars()
            .next()
            .map_or(self.content.len(), |ch| offset + ch.len_utf8())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.marked_range.take();
        cx.emit(Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range =
            composed_selection(new_text, range.start, new_selected_range_utf16.as_ref());
        cx.emit(Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(line_point.x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

/// The byte offset in `text` of `offset` UTF-16 code units, as the platform's
/// input methods count.
fn utf8_offset(text: &str, offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in text.chars() {
        if utf16_count >= offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }
    utf8_offset
}

/// The selection after an input method puts `new_text` at byte `start`: it
/// gives the selection in UTF-16 units within `new_text`, or none, which
/// puts the cursor after it.
fn composed_selection(
    new_text: &str,
    start: usize,
    selected_utf16: Option<&Range<usize>>,
) -> Range<usize> {
    match selected_utf16 {
        Some(selected) => {
            start + utf8_offset(new_text, selected.start)
                ..start + utf8_offset(new_text, selected.end)
        }
        None => start + new_text.len()..start + new_text.len(),
    }
}

struct TextElement {
    input: gpui::Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), rgb(MUTED).into())
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = line.x_for_index(cursor);
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    rgb(ACCENT),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    rgba(0x82b2ff55),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection)
        }
        let Some(line) = prepaint.line.take() else {
            return;
        };
        if let Err(error) = line.paint(bounds.origin, window.line_height(), window, cx) {
            eprintln!("Could not draw a text field: {error:#}");
        }
        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        div()
            .flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::confirm))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .px(px(10.))
            .py(px(6.))
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(if focused { ACCENT } else { EDGE }))
            .bg(rgb(FRAME))
            .text_color(rgb(TEXT))
            .text_size(px(14.))
            .line_height(px(20.))
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::*;

    /// A window on GPUI's test platform holding only the field, focused, with
    /// its keys bound as the app binds them.
    fn field(cx: &mut TestAppContext) -> (Entity<TextInput>, &mut VisualTestContext) {
        cx.update(|cx| cx.bind_keys(bindings()));
        let (input, cx) = cx.add_window_view(|_, cx| TextInput::new("", cx));
        cx.focus(&input);
        (input, cx)
    }

    /// The field's text and selection, in bytes. Fails unless the selection
    /// lies on character boundaries.
    fn state(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> (String, Range<usize>) {
        input.read_with(cx, |input, _| {
            let text = input.content.to_string();
            let selection = input.selected_range.clone();
            assert!(
                text.is_char_boundary(selection.start) && text.is_char_boundary(selection.end),
                "selection {selection:?} splits a character of {text:?}"
            );
            (text, selection)
        })
    }

    #[gpui::test]
    fn typing_puts_text_at_the_cursor(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        cx.simulate_input("http://127.0.0.1:3773");
        assert_eq!(state(&input, cx), ("http://127.0.0.1:3773".into(), 21..21));
        cx.simulate_keystrokes("left left left");
        cx.simulate_input("8");
        assert_eq!(state(&input, cx), ("http://127.0.0.1:38773".into(), 19..19));
    }

    #[gpui::test]
    fn select_all_then_typing_replaces_the_text(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        cx.simulate_input("http://localhost:80");
        cx.simulate_keystrokes("secondary-a");
        assert_eq!(state(&input, cx), ("http://localhost:80".into(), 0..19));
        cx.simulate_input("http://127.0.0.1:3773");
        assert_eq!(state(&input, cx), ("http://127.0.0.1:3773".into(), 21..21));
    }

    #[gpui::test]
    fn backspace_and_delete_remove_whole_characters(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        // 1, 2, 3, 4 and 1 bytes.
        cx.simulate_input("aéｈ😀b");
        assert_eq!(state(&input, cx), ("aéｈ😀b".into(), 11..11));
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&input, cx), ("aéｈ😀".into(), 10..10));
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&input, cx), ("aéｈ".into(), 6..6));
        cx.simulate_keystrokes("left delete");
        assert_eq!(state(&input, cx), ("aé".into(), 3..3));
        cx.simulate_keystrokes("left backspace");
        assert_eq!(state(&input, cx), ("é".into(), 0..0));
        cx.simulate_keystrokes("backspace delete delete");
        assert_eq!(state(&input, cx), (String::new(), 0..0));
    }

    #[gpui::test]
    fn arrows_home_and_end_move_by_character(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        // 1, 2 and 4 bytes: 7 in all.
        cx.simulate_input("aé😀");
        let cursor = |keys: &str, cx: &mut VisualTestContext| {
            cx.simulate_keystrokes(keys);
            state(&input, cx).1
        };
        assert_eq!(cursor("home", cx), 0..0);
        assert_eq!(cursor("left", cx), 0..0);
        assert_eq!(cursor("right", cx), 1..1);
        assert_eq!(cursor("right", cx), 3..3);
        assert_eq!(cursor("right", cx), 7..7);
        assert_eq!(cursor("right", cx), 7..7);
        assert_eq!(cursor("left", cx), 3..3);
        assert_eq!(cursor("home end", cx), 7..7);
    }

    #[gpui::test]
    fn cut_copy_and_paste_go_through_the_clipboard(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        let clipboard = |cx: &mut VisualTestContext| {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default()
        };
        cx.simulate_input("aé:80");
        cx.simulate_keystrokes("shift-left shift-left shift-left secondary-c");
        assert_eq!(clipboard(cx), ":80");
        cx.simulate_keystrokes("end secondary-v");
        assert_eq!(state(&input, cx), ("aé:80:80".into(), 9..9));

        cx.simulate_keystrokes("shift-left shift-left shift-left secondary-x");
        assert_eq!(state(&input, cx), ("aé:80".into(), 6..6));
        assert_eq!(clipboard(cx), ":80");

        // A pasted line break would end up inside the address.
        cx.write_to_clipboard(ClipboardItem::new_string(":3773\r\n/\n".into()));
        cx.simulate_keystrokes("secondary-a secondary-v");
        assert_eq!(state(&input, cx), (":3773/".into(), 6..6));
    }

    #[gpui::test]
    fn a_composition_after_non_ascii_text_commits_where_it_was_marked(cx: &mut TestAppContext) {
        let (input, cx) = field(cx);
        // 2 UTF-16 units, 4 bytes.
        cx.simulate_input("😀");
        // What an input method sends while composing かな, then 仮名: each
        // replaces the marked text. The second selects な, UTF-16 unit 1..2
        // within the composed text.
        let (marked, selected) = input.update_in(cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "か", None, window, cx);
            input.replace_and_mark_text_in_range(None, "かな", Some(1..2), window, cx);
            (
                input.marked_text_range(window, cx),
                input
                    .selected_text_range(false, window, cx)
                    .map(|selection| selection.range),
            )
        });
        assert_eq!(state(&input, cx), ("😀かな".into(), 7..10));
        assert_eq!((marked, selected), (Some(2..4), Some(3..4)));

        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "仮名", window, cx);
        });
        assert_eq!(state(&input, cx), ("😀仮名".into(), 10..10));
        assert_eq!(
            input.read_with(cx, |input, _| input.marked_range.clone()),
            None
        );
    }

    #[test]
    fn a_composed_selection_is_counted_within_the_composed_text() {
        // "a" before the composition, then "かな" (3 bytes, 1 UTF-16 unit
        // each) composed at byte 1 with the cursor after "か": byte 4, on a
        // character boundary of "aかな". Counting from the start of the whole
        // text instead would put it at byte 2, inside "か".
        let content = "aかな";
        let selection = composed_selection("かな", 1, Some(&(1..1)));
        assert_eq!(selection, 4..4);
        assert!(content.is_char_boundary(selection.start));

        // A selection over all of an emoji: 2 UTF-16 units, 4 bytes.
        assert_eq!(composed_selection("😀", 1, Some(&(0..2))), 1..5);
        // No selection: the cursor goes after the composed text.
        assert_eq!(composed_selection("かな", 1, None), 7..7);
    }
}
