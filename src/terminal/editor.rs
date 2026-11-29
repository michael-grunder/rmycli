//! Interactive line editing, history search state, and pending confirmations.
use std::collections::VecDeque;
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyEventState, KeyModifiers};

use super::render::Popup;
use crate::history;

#[derive(Default)]
pub(super) struct Editor {
    pub(super) line: String,
    pub(super) cursor: usize,
    pub(super) history: VecDeque<String>,
    pub(super) history_store: Option<history::Store>,
    pub(super) history_index: Option<usize>,
    pub(super) draft: String,
}

impl Editor {
    pub(super) fn insert(&mut self, text: &str) {
        self.line.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub(super) fn replace(&mut self, span: Range<usize>, text: &str) {
        self.line.replace_range(span.clone(), text);
        self.cursor = span.start + text.len();
    }

    pub(super) fn left(&mut self) {
        self.cursor = self.line[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
    }

    pub(super) fn right(&mut self) {
        self.cursor += self.line[self.cursor..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
    }

    pub(super) fn edit(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) => {
                self.line.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.line.len(),
            KeyCode::Up => self.history(true),
            KeyCode::Down => self.history(false),
            KeyCode::Backspace if self.cursor > 0 => {
                let end = self.cursor;
                self.left();
                self.line.drain(self.cursor..end);
            }
            KeyCode::Delete if self.cursor < self.line.len() => {
                self.line.remove(self.cursor);
            }
            _ => {}
        }
    }

    pub(super) fn remember(&mut self) {
        if history::persistable(&self.line)
            && self.history.back() != Some(&self.line)
        {
            self.history.push_back(self.line.clone());
            if let Some(store) = &mut self.history_store {
                store.remember(&self.line);
            }
        }
        if self.history.len() > history::LIMIT {
            self.history.pop_front();
        }
        self.history_index = None;
    }

    pub(super) fn history(&mut self, up: bool) {
        if self.history.is_empty() {
            return;
        }
        if self.history_index.is_none() {
            self.draft.clone_from(&self.line);
        }
        let index = self.history_index.unwrap_or(self.history.len());
        let index = if up {
            index.saturating_sub(1)
        } else {
            (index + 1).min(self.history.len())
        };
        self.line = self.history.get(index).unwrap_or(&self.draft).clone();
        self.history_index = (index < self.history.len()).then_some(index);
        self.cursor = self.line.len();
    }
}

pub(super) struct HistorySearch {
    pub(super) query: Editor,
    pub(super) popup: Popup,
}

impl HistorySearch {
    pub(super) fn status(&self) -> String {
        format!(
            "{} matches • Ctrl-R/↓ next • ↑ previous • Enter recall • Esc/Ctrl-C cancel • 'term exact",
            self.popup.candidates.len()
        )
    }

    pub(super) fn refresh(&mut self, history: &VecDeque<String>) {
        self.popup.candidates = history::search(history, &self.query.line);
        self.popup.selected = 0;
    }
}

#[derive(Default)]
pub(super) struct Pending {
    pub(super) args: Option<Vec<Vec<u8>>>,
    pub(super) confirmation: Option<u64>,
}

impl Pending {
    pub(super) fn decide(&mut self, yes: bool) -> Option<Vec<Vec<u8>>> {
        self.confirmation = None;
        let args = self.args.take();
        if yes { args } else { None }
    }
}

/// With all keys reported as escape codes, the terminal sends the base key and
/// a Caps Lock flag rather than the typed character.
pub(super) fn apply_caps_lock(mut key: KeyEvent) -> KeyEvent {
    if key.state.contains(KeyEventState::CAPS_LOCK)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && let KeyCode::Char(c) = key.code
    {
        key.code = KeyCode::Char(c.to_uppercase().next().unwrap_or(c));
    }
    key
}
