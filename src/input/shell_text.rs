//! Single-line editing for a focused shell control.
//!
//! The host owns focus and routes keyboard and IME events to the editor
//! before handling any terminal input. Unhandled keys belong to the enclosing
//! shell view (for example Enter and Escape).

use std::{borrow::Cow, ops::Range};

use winit::{
    event::{ElementState, Ime, KeyEvent},
    keyboard::{Key, ModifiersState, NamedKey},
};

use crate::{
    font::grapheme_ranges,
    renderer::{ShellLineLayout, TextCaret},
};

use super::ime;

#[derive(Debug, Default)]
pub struct TextInput {
    text: String,
    anchor: usize,
    caret: TextCaret,
    ime: ime::State,
}

/// The visible line, including uncommitted IME text when composing. All
/// offsets refer to `text`, not to the editor's committed value.
pub struct TextInputView<'a> {
    pub text: Cow<'a, str>,
    pub caret: Option<TextCaret>,
    pub selection: Range<usize>,
    pub preedit: Option<Range<usize>>,
}

impl TextInput {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret.byte)..self.anchor.max(self.caret.byte)
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    /// Move to a caret returned by the line layout, optionally extending the
    /// selection. Out-of-range or stale positions snap to a grapheme boundary.
    pub fn set_caret(&mut self, mut caret: TextCaret, extend: bool) {
        caret.byte = boundary_at_or_after(&self.text, caret.byte);
        self.caret = caret;
        if !extend {
            self.anchor = caret.byte;
        }
    }

    /// Insert committed text or paste, replacing the current selection.
    pub fn insert(&mut self, text: &str) {
        let text = single_line(text);
        if !text.is_empty() {
            self.replace(self.selection(), &text);
        }
    }

    pub fn delete_selection(&mut self) {
        self.replace(self.selection(), "");
    }

    /// Consume a focused keyboard event or leave it for the enclosing view.
    /// Use the layout of the current line for visual caret movement.
    pub fn key(
        &mut self,
        event: &KeyEvent,
        modifiers: ModifiersState,
        layout: &ShellLineLayout,
    ) -> bool {
        if self.ime.composing() || event.state == ElementState::Released {
            return true;
        }
        self.edit_key(
            event.logical_key.as_ref(),
            event.text.as_deref(),
            modifiers,
            layout,
        )
    }

    fn edit_key(
        &mut self,
        key: Key<&str>,
        text: Option<&str>,
        modifiers: ModifiersState,
        layout: &ShellLineLayout,
    ) -> bool {
        let extend = modifiers.shift_key();
        let control = modifiers.control_key() || modifiers.super_key();
        match key {
            Key::Named(NamedKey::ArrowLeft) => self.move_horizontal(layout, false, extend),
            Key::Named(NamedKey::ArrowRight) => self.move_horizontal(layout, true, extend),
            Key::Named(NamedKey::Home) => self.set_caret(layout.hit_test(0.0), extend),
            Key::Named(NamedKey::End) => self.set_caret(layout.hit_test(layout.advance), extend),
            Key::Named(NamedKey::Backspace) => self.delete(false),
            Key::Named(NamedKey::Delete) => self.delete(true),
            Key::Character(ch)
                if control && !modifiers.alt_key() && ch.eq_ignore_ascii_case("a") =>
            {
                self.anchor = 0;
                self.caret = TextCaret {
                    byte: self.text.len(),
                    trailing: true,
                };
            }
            Key::Named(NamedKey::Space) if !control || modifiers.alt_key() => {
                self.insert(text.unwrap_or(" "));
            }
            // Some platforms report AltGr as Ctrl+Alt; keep its committed text.
            Key::Character(_) if !control || modifiers.alt_key() => {
                if let Some(text) = text {
                    self.insert(text);
                }
            }
            _ => return false,
        }
        true
    }

    /// Route all IME messages here while focused. A commit replaces the
    /// selection once; preedit only changes the visible line.
    pub fn ime(&mut self, event: &Ime) {
        if let Some(text) = self.ime.update(event) {
            self.insert(text);
        }
    }

    pub fn blur(&mut self) {
        self.ime.reset();
    }

    pub fn view(&self) -> TextInputView<'_> {
        let selection = self.selection();
        if !self.ime.composing() {
            return TextInputView {
                text: Cow::Borrowed(&self.text),
                caret: Some(self.caret),
                selection,
                preedit: None,
            };
        }
        let preedit = self.ime.preedit();
        let visible_preedit = single_line(preedit);
        let start = selection.start;
        let end = start + visible_preedit.len();
        let mut text = self.text.clone();
        text.replace_range(selection, &visible_preedit);
        let cursor = self.ime.preedit_cursor().and_then(|(begin, end)| {
            Some(
                (start + single_line(preedit.get(..begin)?).len())
                    ..(start + single_line(preedit.get(..end)?).len()),
            )
        });
        let caret = cursor.as_ref().map(|cursor| TextCaret {
            byte: boundary_at_or_after(&text, cursor.end),
            trailing: cursor.end != start,
        });
        TextInputView {
            text: Cow::Owned(text),
            caret,
            selection: cursor.unwrap_or(start..start),
            preedit: Some(start..end),
        }
    }

    fn move_horizontal(&mut self, layout: &ShellLineLayout, right: bool, extend: bool) {
        if !extend {
            let spans = layout.selection_spans(self.selection());
            let edge = if right {
                spans.last().map(|span| span.end)
            } else {
                spans.first().map(|span| span.start)
            };
            if let Some(edge) = edge {
                self.set_caret(layout.hit_test(edge), false);
                return;
            }
        }
        self.set_caret(layout.step_caret(self.caret, right), extend);
    }

    fn adjacent(&self, forward: bool) -> usize {
        let ranges = grapheme_ranges(&self.text);
        if forward {
            ranges
                .into_iter()
                .find(|range| range.end > self.caret.byte)
                .map_or(self.text.len(), |range| range.end)
        } else {
            ranges
                .into_iter()
                .rev()
                .find(|range| range.start < self.caret.byte)
                .map_or(0, |range| range.start)
        }
    }

    fn delete(&mut self, forward: bool) {
        let mut range = self.selection();
        if range.is_empty() {
            if forward {
                range.end = self.adjacent(true);
            } else {
                range.start = self.adjacent(false);
            }
        }
        self.replace(range, "");
    }

    fn replace(&mut self, range: Range<usize>, text: &str) {
        let byte = range.start + text.len();
        self.text.replace_range(range, text);
        self.set_caret(
            TextCaret {
                byte,
                trailing: true,
            },
            false,
        );
    }
}

fn boundary_at_or_after(text: &str, byte: usize) -> usize {
    if byte == 0 {
        return 0;
    }
    grapheme_ranges(text)
        .into_iter()
        .find(|range| range.end >= byte)
        .map_or(text.len(), |range| range.end)
}

fn single_line(text: &str) -> Cow<'_, str> {
    let separator = |ch| matches!(ch, '\n' | '\r' | '\t' | '\u{85}' | '\u{2028}' | '\u{2029}');
    if !text.chars().any(|ch| separator(ch) || char::is_control(ch)) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .filter_map(|ch| {
                if separator(ch) {
                    Some(' ')
                } else {
                    (!ch.is_control()).then_some(ch)
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_space_inserts_with_or_without_platform_text() {
        let Ok(mut font) = crate::font::FontStack::load(None, 16.0) else {
            return;
        };
        let line = ShellLineLayout::new(&mut font, "", false);
        let mut input = TextInput::default();
        input.edit_key(
            Key::Named(NamedKey::Space),
            Some(" "),
            ModifiersState::empty(),
            &line,
        );
        input.edit_key(
            Key::Named(NamedKey::Space),
            None,
            ModifiersState::SHIFT,
            &line,
        );
        assert!(!input.edit_key(
            Key::Named(NamedKey::Space),
            None,
            ModifiersState::CONTROL,
            &line
        ));
        assert_eq!(input.text(), "  ");
    }

    #[test]
    fn deletion_keeps_combining_characters_and_emoji_together() {
        let mut input = TextInput::default();
        input.insert("a\u{301}👩‍💻");
        input.delete(false);
        assert_eq!(input.text(), "a\u{301}");
        input.delete(false);
        assert_eq!(input.text(), "");
    }

    #[test]
    fn preedit_replaces_the_visible_selection_and_commits_once() {
        let mut input = TextInput::default();
        input.insert("ab!");
        input.set_caret(
            TextCaret {
                byte: 1,
                trailing: false,
            },
            false,
        );
        input.set_caret(
            TextCaret {
                byte: 2,
                trailing: true,
            },
            true,
        );
        input.ime(&Ime::Preedit("漢字".into(), Some((0, 3))));
        let view = input.view();
        assert_eq!(view.text, "a漢字!");
        assert_eq!(view.preedit, Some(1..7));
        assert_eq!(view.selection, 1..4);
        assert_eq!(input.text(), "ab!");

        input.ime(&Ime::Preedit(String::new(), None));
        input.ime(&Ime::Commit("漢".into()));
        assert_eq!(input.text(), "a漢!");
        assert_eq!(input.view().caret.unwrap().byte, 4);
    }
}
