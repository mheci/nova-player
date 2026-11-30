//! UI-free text editing model for search and URL/magnet fields.
//!
//! [`TextEditState`] owns the text, a UTF-8 byte-indexed cursor, an optional
//! selection anchor and the submit/cancel state. It has no dependency on GPUI,
//! settings, the network or any widget: a front-end feeds it logical keys via
//! [`key_edit`] / [`TextEditState::apply`] and draws the text and placeholder
//! itself. All positions are byte offsets into [`TextEditState::text`], and
//! every operation keeps the cursor on a grapheme boundary.
//!
//! Input is sanitised for single-line search/URL entry: CRLF becomes LF, a lone
//! CR and other control characters are dropped, and both byte and scalar
//! limits are enforced without splitting a grapheme cluster.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

/// Default byte budget for one field.
pub const DEFAULT_MAX_BYTES: usize = 4096;
/// Default Unicode scalar budget for one field.
pub const DEFAULT_MAX_CHARS: usize = 512;

/// A UI-facing effect the front-end must handle after a key action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditEvent {
    /// Enter was pressed; carries the submitted value.
    Submitted(String),
    /// Escape was pressed; the draft was restored to the last submitted value.
    Cancelled,
}

/// A logical editing action, independent of any key-event type.
///
/// Movement variants carry `true` when the selection should be extended
/// (Shift held), `false` when it should be collapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEdit {
    None,
    Insert(char),
    Backspace,
    Delete,
    Left(bool),
    Right(bool),
    WordLeft(bool),
    WordRight(bool),
    LineStart(bool),
    LineEnd(bool),
    SelectAll,
    Copy,
    Cut,
    Paste,
    Submit,
    Cancel,
}

/// Pure draft of a text field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEditState {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    placeholder: String,
    max_bytes: usize,
    max_chars: usize,
    committed: String,
    event: Option<EditEvent>,
}

impl Default for TextEditState {
    fn default() -> Self {
        Self::new()
    }
}

impl TextEditState {
    /// Empty field with an empty placeholder and the default budgets.
    pub fn new() -> Self {
        Self::with_limits("", DEFAULT_MAX_BYTES, DEFAULT_MAX_CHARS)
    }

    /// Empty field with a display-only placeholder and explicit budgets.
    pub fn with_limits(placeholder: impl Into<String>, max_bytes: usize, max_chars: usize) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: None,
            placeholder: placeholder.into(),
            max_bytes,
            max_chars,
            committed: String::new(),
            event: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    /// Last submitted value, restored by [`TextEditState::cancel`].
    pub fn committed(&self) -> &str {
        &self.committed
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Ordered byte range covered by the selection, if any.
    pub fn selection_range(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some(anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    /// Selected text, or an empty slice when there is no selection.
    pub fn selected_text(&self) -> &str {
        self.selection_range().map_or("", |range| &self.text[range])
    }

    /// Replace the whole draft. This also becomes the value restored by
    /// `cancel()` until the next submit.
    pub fn set_text(&mut self, text: &str) {
        let text = prepare(text, self.max_bytes, self.max_chars);
        self.cursor = text.len();
        self.text = text;
        self.anchor = None;
        self.committed = self.text.clone();
        self.event = None;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
    }

    /// Insert text at the cursor, replacing any selection.
    pub fn insert(&mut self, text: &str) {
        let range = self.selection_range().unwrap_or(self.cursor..self.cursor);
        let removed = &self.text[range.clone()];
        let budget_bytes = self
            .max_bytes
            .saturating_sub(self.text.len() - removed.len());
        let budget_chars = self
            .max_chars
            .saturating_sub(self.text.chars().count() - removed.chars().count());
        let input = prepare(text, budget_bytes, budget_chars);
        let mut next = String::with_capacity(self.text.len() + input.len());
        next.push_str(&self.text[..range.start]);
        next.push_str(&input);
        next.push_str(&self.text[range.end..]);
        self.cursor = range.start + input.len();
        self.text = next;
        self.anchor = None;
    }

    /// Insert one scalar. Control characters are dropped by `sanitize`.
    pub fn insert_char(&mut self, c: char) {
        self.insert(&c.to_string());
    }

    /// Delete the selection, or the grapheme before the cursor.
    pub fn backspace(&mut self) {
        if let Some(range) = self.selection_range() {
            self.remove(range);
            return;
        }
        if self.cursor > 0 {
            let start = prev_grapheme(&self.text, self.cursor);
            self.remove(start..self.cursor);
        }
    }

    /// Delete the selection, or the grapheme after the cursor.
    pub fn delete(&mut self) {
        if let Some(range) = self.selection_range() {
            self.remove(range);
            return;
        }
        if self.cursor < self.text.len() {
            let end = next_grapheme(&self.text, self.cursor);
            self.remove(self.cursor..end);
        }
    }

    pub fn move_left(&mut self, extend: bool) {
        let from = if extend {
            self.cursor
        } else {
            self.selection_range().map_or(self.cursor, |r| r.start)
        };
        let target = prev_grapheme(&self.text, from);
        self.move_cursor(target, extend);
    }

    pub fn move_right(&mut self, extend: bool) {
        let from = if extend {
            self.cursor
        } else {
            self.selection_range().map_or(self.cursor, |r| r.end)
        };
        let target = next_grapheme(&self.text, from);
        self.move_cursor(target, extend);
    }

    /// Ctrl+Left: move to the start of the previous word (URL components and
    /// search terms are word runs; separators are skipped).
    pub fn move_word_left(&mut self, extend: bool) {
        let from = self.selection_range().map_or(self.cursor, |r| r.start);
        let target = word_left(&self.text, from);
        self.move_cursor(target, extend && from == self.cursor);
    }

    /// Ctrl+Right: move past the next word run.
    pub fn move_word_right(&mut self, extend: bool) {
        let from = self.selection_range().map_or(self.cursor, |r| r.end);
        let target = word_right(&self.text, from);
        self.move_cursor(target, extend && from == self.cursor);
    }

    /// Home: start of the current line (after the preceding LF).
    pub fn move_line_start(&mut self, extend: bool) {
        let from = self.selection_range().map_or(self.cursor, |r| r.start);
        let target = self.text[..from].rfind('\n').map_or(0, |index| index + 1);
        self.move_cursor(target, extend && from == self.cursor);
    }

    /// End: end of the current line (before the following LF).
    pub fn move_line_end(&mut self, extend: bool) {
        let from = self.selection_range().map_or(self.cursor, |r| r.end);
        let target = self.text[from..]
            .find('\n')
            .map_or(self.text.len(), |index| from + index);
        self.move_cursor(target, extend && from == self.cursor);
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.text.len();
    }

    /// Text to write to the clipboard, if a selection exists.
    pub fn copy(&self) -> Option<String> {
        self.selection_range()
            .filter(|range| !range.is_empty())
            .map(|range| self.text[range].to_owned())
    }

    /// Copy the selection and remove it from the draft.
    pub fn cut(&mut self) -> Option<String> {
        let copied = self.copy();
        if let Some(range) = self.selection_range() {
            self.remove(range);
        }
        copied
    }

    /// Insert clipboard text, sanitised and bounded like typed input.
    pub fn paste(&mut self, text: &str) {
        self.insert(text);
    }

    /// Accept the draft as the submitted value. The front-end consumes the
    /// event with `take_event()`.
    pub fn submit(&mut self) {
        self.committed = self.text.clone();
        self.event = Some(EditEvent::Submitted(self.committed.clone()));
    }

    /// Restore the last submitted value and collapse the selection.
    pub fn cancel(&mut self) {
        self.text = self.committed.clone();
        self.cursor = self.text.len();
        self.anchor = None;
        self.event = Some(EditEvent::Cancelled);
    }

    /// Take the pending submit/cancel event, if any.
    pub fn take_event(&mut self) -> Option<EditEvent> {
        self.event.take()
    }

    /// Apply a logical key. `clipboard` is only read for Paste; `Some` returned
    /// is text the front-end should write to the clipboard.
    pub fn apply(&mut self, edit: KeyEdit, clipboard: &str) -> Option<String> {
        match edit {
            KeyEdit::None => None,
            KeyEdit::Insert(c) => {
                self.insert_char(c);
                None
            }
            KeyEdit::Backspace => {
                self.backspace();
                None
            }
            KeyEdit::Delete => {
                self.delete();
                None
            }
            KeyEdit::Left(extend) => {
                self.move_left(extend);
                None
            }
            KeyEdit::Right(extend) => {
                self.move_right(extend);
                None
            }
            KeyEdit::WordLeft(extend) => {
                self.move_word_left(extend);
                None
            }
            KeyEdit::WordRight(extend) => {
                self.move_word_right(extend);
                None
            }
            KeyEdit::LineStart(extend) => {
                self.move_line_start(extend);
                None
            }
            KeyEdit::LineEnd(extend) => {
                self.move_line_end(extend);
                None
            }
            KeyEdit::SelectAll => {
                self.select_all();
                None
            }
            KeyEdit::Copy => self.copy(),
            KeyEdit::Cut => self.cut(),
            KeyEdit::Paste => {
                self.paste(clipboard);
                None
            }
            KeyEdit::Submit => {
                self.submit();
                None
            }
            KeyEdit::Cancel => {
                self.cancel();
                None
            }
        }
    }

    fn move_cursor(&mut self, target: usize, extend: bool) {
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = target;
    }

    fn remove(&mut self, range: Range<usize>) {
        let start = range.start;
        self.text.replace_range(range, "");
        self.cursor = start;
        self.anchor = None;
    }
}

/// Map a logical key name (GPUI's lowercase `keystroke.key`) and the Control /
/// Shift modifiers to one editing action. Alt is left to the window shell.
pub fn key_edit(key: &str, ctrl: bool, shift: bool) -> KeyEdit {
    let lower = key.to_ascii_lowercase();
    if ctrl {
        return match lower.as_str() {
            "a" => KeyEdit::SelectAll,
            "c" => KeyEdit::Copy,
            "v" => KeyEdit::Paste,
            "x" => KeyEdit::Cut,
            "left" => KeyEdit::WordLeft(shift),
            "right" => KeyEdit::WordRight(shift),
            "home" => KeyEdit::LineStart(shift),
            "end" => KeyEdit::LineEnd(shift),
            _ => KeyEdit::None,
        };
    }
    match lower.as_str() {
        "backspace" => KeyEdit::Backspace,
        "delete" => KeyEdit::Delete,
        "left" => KeyEdit::Left(shift),
        "right" => KeyEdit::Right(shift),
        "home" => KeyEdit::LineStart(shift),
        "end" => KeyEdit::LineEnd(shift),
        "enter" | "return" => KeyEdit::Submit,
        "escape" | "esc" => KeyEdit::Cancel,
        "space" => KeyEdit::Insert(' '),
        _ => {
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_control() => KeyEdit::Insert(c),
                _ => KeyEdit::None,
            }
        }
    }
}

/// Sanitise and bound a string to the field's byte and scalar budgets.
fn prepare(text: &str, max_bytes: usize, max_chars: usize) -> String {
    let out = sanitize(text);
    if out.len() <= max_bytes && out.chars().count() <= max_chars {
        return out;
    }
    let mut end = 0;
    let mut bytes: usize = 0;
    let mut chars: usize = 0;
    for (index, grapheme) in out.grapheme_indices(true) {
        let g_bytes = grapheme.len();
        let g_chars = grapheme.chars().count();
        if bytes.saturating_add(g_bytes) > max_bytes || chars.saturating_add(g_chars) > max_chars {
            break;
        }
        bytes += g_bytes;
        chars += g_chars;
        end = index + g_bytes;
    }
    let mut out = out;
    out.truncate(end);
    out
}

/// CRLF is one LF; a lone CR and every other control scalar are dropped.
fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    out.push('\n');
                    chars.next();
                }
            }
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn prev_grapheme(text: &str, at: usize) -> usize {
    text[..at]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(index, _)| index)
}

fn next_grapheme(text: &str, at: usize) -> usize {
    let mut graphemes = text[at..].grapheme_indices(true);
    graphemes.next();
    graphemes.next().map_or(text.len(), |(index, _)| at + index)
}

fn is_word(grapheme: &str) -> bool {
    grapheme.chars().any(|c| c.is_alphanumeric() || c == '_')
}

fn word_left(text: &str, from: usize) -> usize {
    let mut boundary = from;
    let mut saw_word = false;
    for (index, grapheme) in text[..from].grapheme_indices(true).rev() {
        if is_word(grapheme) {
            saw_word = true;
        } else if saw_word {
            break;
        }
        boundary = index;
    }
    boundary
}

fn word_right(text: &str, from: usize) -> usize {
    let mut boundary = from;
    let mut saw_word = false;
    for (index, grapheme) in text[from..].grapheme_indices(true) {
        if is_word(grapheme) {
            saw_word = true;
        } else if saw_word {
            break;
        }
        boundary = from + index + grapheme.len();
    }
    boundary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_and_backspace_respect_utf8_and_grapheme_boundaries() {
        let mut state = TextEditState::new();
        state.set_text("a🦀b");
        assert_eq!(state.cursor(), "a🦀b".len());
        state.move_left(false);
        assert_eq!(state.cursor(), 5, "cursor steps over the 'b'");
        state.move_left(false);
        assert_eq!(state.cursor(), 1, "cursor lands before the whole emoji");
        assert!(state.text().is_char_boundary(state.cursor()));
        state.move_left(false);
        state.backspace();
        assert_eq!(state.text(), "a🦀b");
        state.delete();
        assert_eq!(state.text(), "🦀b");
        state.delete();
        assert_eq!(state.text(), "b");
        assert_eq!(state.cursor(), 0);
        state.insert_char('é');
        assert_eq!(state.text(), "éb");
        assert_eq!(state.cursor(), 2);
    }

    #[test]
    fn extended_graphemes_are_single_units() {
        // combining accent, skin-tone modifier, ZWJ family, Regional-Indicators
        let cases = [
            "e\u{301}",
            "👍🏽",
            "👨\u{200d}👩\u{200d}👧",
            "🇺🇸",
            "🦀\u{fe0f}",
        ];
        for text in cases {
            let mut state = TextEditState::new();
            state.set_text(text);
            state.move_left(false);
            assert_eq!(state.cursor(), 0, "one grapheme: {text:?}");
            state.move_right(false);
            assert_eq!(state.cursor(), text.len(), "one grapheme: {text:?}");
            state.backspace();
            assert_eq!(state.text(), "", "backspace must remove {text:?}");
        }
    }

    #[test]
    fn crlf_is_normalised_and_line_moves_never_split_it() {
        let mut state = TextEditState::new();
        state.set_text("a\r\nb\rc\u{0}d\u{7}e\nf");
        assert_eq!(
            state.text(),
            "a\nbcde\nf",
            "CRLF is one LF, controls are dropped"
        );

        state.apply(KeyEdit::LineStart(false), "");
        assert_eq!(state.cursor(), 7);
        state.apply(KeyEdit::LineEnd(false), "");
        assert_eq!(state.cursor(), 8);
        state.apply(KeyEdit::Left(false), "");
        assert_eq!(state.cursor(), 7);
        state.apply(KeyEdit::Left(false), "");
        assert_eq!(state.cursor(), 6, "the LF before the last line is one unit");
        assert!(state.text().is_char_boundary(state.cursor()));
        state.apply(KeyEdit::Left(false), "");
        assert_eq!(state.cursor(), 5);
        state.apply(KeyEdit::LineEnd(false), "");
        assert_eq!(state.cursor(), 6);
        state.apply(KeyEdit::LineStart(false), "");
        assert_eq!(state.cursor(), 2);

        state.apply(KeyEdit::Insert('\r'), "");
        assert_eq!(state.text(), "a\nbcde\nf", "typed controls are dropped");
        state.apply(KeyEdit::Paste, "x\u{0}\u{7}\r\ny");
        assert_eq!(
            state.text(),
            "a\nx\nybcde\nf",
            "pasted controls are dropped"
        );

        state.clear();
        state.paste("x\r\ny");
        assert_eq!(state.text(), "x\ny");
    }

    #[test]
    fn selection_copy_cut_and_paste() {
        let mut state = TextEditState::new();
        state.set_text("magnet:?xt=urn:btih:ABC");
        state.select_all();
        assert_eq!(state.anchor(), Some(0));
        assert_eq!(state.cursor(), state.text().len());
        assert_eq!(state.copy().as_deref(), Some("magnet:?xt=urn:btih:ABC"));

        state.move_right(false);
        state.move_left(true);
        assert_eq!(state.selected_text(), "C");
        assert_eq!(state.copy().as_deref(), Some("C"));
        assert_eq!(state.cut().as_deref(), Some("C"));
        assert_eq!(state.text(), "magnet:?xt=urn:btih:AB");
        assert!(!state.has_selection());

        state.apply(KeyEdit::Paste, "🦀\r\nxyz");
        assert_eq!(state.text(), "magnet:?xt=urn:btih:AB🦀\nxyz");
        assert_eq!(state.cursor(), state.text().len());
    }

    #[test]
    fn selection_is_replaced_by_typing_and_backspace() {
        let mut state = TextEditState::new();
        state.set_text("hello world");
        for _ in 0..6 {
            state.move_left(true);
        }
        assert_eq!(state.selected_text(), " world");
        state.insert("there");
        assert_eq!(state.text(), "hellothere");
        assert!(!state.has_selection());

        state.select_all();
        state.backspace();
        assert_eq!(state.text(), "");
        assert_eq!(state.cursor(), 0);
    }

    #[test]
    fn byte_and_scalar_limits_are_enforced_without_splitting_graphemes() {
        let mut state = TextEditState::with_limits("Find media", 8, 3);
        assert_eq!(state.placeholder(), "Find media");
        assert_eq!(state.max_bytes(), 8);
        assert_eq!(state.max_chars(), 3);

        state.paste("a🦀👨\u{200d}👩z");
        assert_eq!(
            state.text(),
            "a🦀",
            "byte budget stops before the ZWJ family"
        );
        assert_eq!(state.cursor(), 5);
        assert!(state.text().is_char_boundary(state.cursor()));

        state.clear();
        state.paste("🦀🦀🦀🦀");
        assert_eq!(
            state.text(),
            "🦀🦀",
            "scalar budget wins when it is tighter"
        );
        assert!(state.text().is_char_boundary(state.cursor()));

        // Replacing a selection frees capacity for the new text.
        let mut roomy = TextEditState::with_limits("", 64, 64);
        roomy.set_text("🦀🦀");
        roomy.select_all();
        roomy.insert("abcd");
        assert_eq!(roomy.text(), "abcd");
        assert_eq!(roomy.cursor(), 4);
    }

    #[test]
    fn submit_and_cancel_track_the_committed_value() {
        let mut state = TextEditState::new();
        state.set_text("initial");
        state.insert_char('!');
        state.apply(KeyEdit::Submit, "");
        assert_eq!(
            state.take_event(),
            Some(EditEvent::Submitted("initial!".into()))
        );
        assert_eq!(state.committed(), "initial!");
        assert_eq!(state.take_event(), None);

        state.insert_char('?');
        state.apply(KeyEdit::Cancel, "");
        assert_eq!(state.take_event(), Some(EditEvent::Cancelled));
        assert_eq!(state.text(), "initial!");
        assert_eq!(state.cursor(), state.text().len());
        assert_eq!(state.anchor(), None);
    }

    #[test]
    fn key_mapping_covers_editing_keys_and_control_combos() {
        assert_eq!(key_edit("backspace", false, false), KeyEdit::Backspace);
        assert_eq!(key_edit("delete", false, false), KeyEdit::Delete);
        assert_eq!(key_edit("left", false, false), KeyEdit::Left(false));
        assert_eq!(key_edit("right", false, true), KeyEdit::Right(true));
        assert_eq!(key_edit("home", false, false), KeyEdit::LineStart(false));
        assert_eq!(key_edit("end", false, false), KeyEdit::LineEnd(false));
        assert_eq!(key_edit("enter", false, false), KeyEdit::Submit);
        assert_eq!(key_edit("return", false, false), KeyEdit::Submit);
        assert_eq!(key_edit("escape", false, false), KeyEdit::Cancel);
        assert_eq!(key_edit("esc", false, false), KeyEdit::Cancel);
        assert_eq!(key_edit("a", true, false), KeyEdit::SelectAll);
        assert_eq!(key_edit("c", true, false), KeyEdit::Copy);
        assert_eq!(key_edit("v", true, false), KeyEdit::Paste);
        assert_eq!(key_edit("x", true, false), KeyEdit::Cut);
        assert_eq!(key_edit("left", true, false), KeyEdit::WordLeft(false));
        assert_eq!(key_edit("right", true, true), KeyEdit::WordRight(true));
        assert_eq!(key_edit("A", true, false), KeyEdit::SelectAll);
        assert_eq!(key_edit("A", false, false), KeyEdit::Insert('A'));
        assert_eq!(key_edit("a", false, false), KeyEdit::Insert('a'));
        assert_eq!(key_edit("?", false, false), KeyEdit::Insert('?'));
        assert_eq!(key_edit("space", false, false), KeyEdit::Insert(' '));
        assert_eq!(key_edit("\u{0}", false, false), KeyEdit::None);
        assert_eq!(key_edit("f11", false, false), KeyEdit::None);
        assert_eq!(key_edit("s", true, false), KeyEdit::None);
    }

    #[test]
    fn key_actions_drive_the_whole_field() {
        let mut state = TextEditState::new();
        for c in "magnet:?xt=btih".chars() {
            state.apply(key_edit(&c.to_string(), false, false), "");
        }
        assert_eq!(state.text(), "magnet:?xt=btih");
        state.apply(key_edit("a", true, false), "");
        assert!(state.has_selection());
        state.apply(key_edit("c", true, false), "");
        state.apply(key_edit("v", true, false), "magnet:?xt=btih");
        assert_eq!(state.text(), "magnet:?xt=btih");
        state.apply(key_edit("enter", false, false), "");
        assert_eq!(
            state.take_event(),
            Some(EditEvent::Submitted("magnet:?xt=btih".into()))
        );
    }

    #[test]
    fn word_moves_skip_url_separators_and_keep_graphemes_intact() {
        let mut state = TextEditState::new();
        state.set_text("https://e\u{301}xample.com/🦀");
        state.move_word_left(false);
        assert_eq!(state.cursor(), 18, "at the start of 'com'");
        state.move_word_left(false);
        assert_eq!(state.cursor(), 8, "across punctuation to the accented word");
        assert_eq!(&state.text()[8..11], "e\u{301}");
        state.move_word_right(false);
        assert_eq!(
            state.cursor(),
            17,
            "past 'e-acute xample' to the next separator"
        );
        state.move_word_right(false);
        assert_eq!(state.cursor(), 21);
        state.move_word_right(false);
        assert_eq!(state.cursor(), state.text().len());
    }
}
