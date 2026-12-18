use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::mentions::AttachedFile;
use crate::modes::{EditorKeymap, VimMode};

/// Multi-line UTF-8 char-indexed composer supporting Emacs & Vim keymaps,
/// prompt history, `@file#L10-L45` chips, `!shell` detection, and `Esc Esc` rewind detection.
#[derive(Debug, Clone)]
pub struct InputComposer {
    buffer: String,
    cursor_chars: usize,
    history: Vec<String>,
    history_cursor: Option<usize>,
    draft_before_history: String,
    pub attached_files: Vec<AttachedFile>,
    pub keymap: EditorKeymap,
    pub vim_mode: VimMode,
    pending_vim_d: bool,
    last_escape: Option<Instant>,
}

impl Default for InputComposer {
    fn default() -> Self {
        Self {
            buffer: String::new(),
            cursor_chars: 0,
            history: Vec::new(),
            history_cursor: None,
            draft_before_history: String::new(),
            attached_files: Vec::new(),
            keymap: EditorKeymap::Emacs,
            vim_mode: VimMode::Insert,
            pending_vim_d: false,
            last_escape: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerKeyOutcome {
    Handled,
    Submit,
    DoubleEscapeRewind,
}

impl InputComposer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn cursor_chars(&self) -> usize {
        self.cursor_chars
    }

    pub fn set_keymap(&mut self, keymap: EditorKeymap) {
        self.keymap = keymap;
        self.vim_mode = VimMode::Insert;
        self.pending_vim_d = false;
    }

    /// Registers an Escape press and returns `true` if a second Escape arrived within 500ms (`Esc Esc` rewind).
    pub fn record_escape_and_check_double(&mut self) -> bool {
        let now = Instant::now();
        let is_double = self
            .last_escape
            .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(500));
        if is_double {
            self.last_escape = None;
            true
        } else {
            self.last_escape = Some(now);
            false
        }
    }

    fn byte_index_at_char(&self, char_pos: usize) -> usize {
        self.buffer
            .char_indices()
            .nth(char_pos)
            .map(|(b, _)| b)
            .unwrap_or(self.buffer.len())
    }

    pub fn insert_char(&mut self, ch: char) {
        let byte_idx = self.byte_index_at_char(self.cursor_chars);
        self.buffer.insert(byte_idx, ch);
        self.cursor_chars += 1;
        self.history_cursor = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        let byte_idx = self.byte_index_at_char(self.cursor_chars);
        self.buffer.insert_str(byte_idx, s);
        self.cursor_chars += s.chars().count();
        self.history_cursor = None;
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn backspace(&mut self) {
        if self.cursor_chars == 0 {
            return;
        }
        let end = self.byte_index_at_char(self.cursor_chars);
        let start = self.byte_index_at_char(self.cursor_chars - 1);
        self.buffer.replace_range(start..end, "");
        self.cursor_chars -= 1;
        self.history_cursor = None;
    }

    pub fn delete_forward(&mut self) {
        let total = self.buffer.chars().count();
        if self.cursor_chars >= total {
            return;
        }
        let start = self.byte_index_at_char(self.cursor_chars);
        let end = self.byte_index_at_char(self.cursor_chars + 1);
        self.buffer.replace_range(start..end, "");
        self.history_cursor = None;
    }

    pub fn move_left(&mut self) {
        self.cursor_chars = self.cursor_chars.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let total = self.buffer.chars().count();
        if self.cursor_chars < total {
            self.cursor_chars += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor_chars = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor_chars = self.buffer.chars().count();
    }

    pub fn clear_to_start(&mut self) {
        let end = self.byte_index_at_char(self.cursor_chars);
        self.buffer.replace_range(0..end, "");
        self.cursor_chars = 0;
        self.history_cursor = None;
    }

    pub fn delete_prev_word(&mut self) {
        if self.cursor_chars == 0 {
            return;
        }
        let chars: Vec<char> = self.buffer.chars().collect();
        let mut idx = self.cursor_chars;
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        let start = self.byte_index_at_char(idx);
        let end = self.byte_index_at_char(self.cursor_chars);
        self.buffer.replace_range(start..end, "");
        self.cursor_chars = idx;
        self.history_cursor = None;
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.buffer = text.into();
        self.cursor_chars = self.buffer.chars().count();
        self.history_cursor = None;
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.cursor_chars = 0;
        self.history_cursor = None;
    }

    pub fn take_submission(&mut self) -> (String, Vec<AttachedFile>) {
        let submitted = self.buffer.trim().to_string();
        if !submitted.is_empty() && self.history.last() != Some(&submitted) {
            self.history.push(submitted.clone());
        }
        self.clear();
        let files = std::mem::take(&mut self.attached_files);
        (submitted, files)
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_cursor {
            None => {
                self.draft_before_history = self.buffer.clone();
                let idx = self.history.len() - 1;
                self.history_cursor = Some(idx);
                self.buffer = self.history[idx].clone();
                self.cursor_chars = self.buffer.chars().count();
            }
            Some(0) => {}
            Some(idx) => {
                let next = idx - 1;
                self.history_cursor = Some(next);
                self.buffer = self.history[next].clone();
                self.cursor_chars = self.buffer.chars().count();
            }
        }
    }

    pub fn history_next(&mut self) {
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_cursor = None;
            self.buffer = std::mem::take(&mut self.draft_before_history);
            self.cursor_chars = self.buffer.chars().count();
        } else {
            let next = idx + 1;
            self.history_cursor = Some(next);
            self.buffer = self.history[next].clone();
            self.cursor_chars = self.buffer.chars().count();
        }
    }

    /// Handles a key event respecting both Emacs and Vim (`Normal` / `Insert`) keymaps.
    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerKeyOutcome {
        if key.code == KeyCode::Esc {
            if self.keymap == EditorKeymap::Vim && self.vim_mode == VimMode::Insert {
                self.vim_mode = VimMode::Normal;
                self.pending_vim_d = false;
                let _ = self.record_escape_and_check_double();
                return ComposerKeyOutcome::Handled;
            }
            if self.record_escape_and_check_double() {
                return ComposerKeyOutcome::DoubleEscapeRewind;
            }
            return ComposerKeyOutcome::Handled;
        }

        self.last_escape = None;

        if self.keymap == EditorKeymap::Vim && self.vim_mode == VimMode::Normal {
            match key.code {
                KeyCode::Char('i') => self.vim_mode = VimMode::Insert,
                KeyCode::Char('a') => {
                    self.move_right();
                    self.vim_mode = VimMode::Insert;
                }
                KeyCode::Char('I') => {
                    self.move_home();
                    self.vim_mode = VimMode::Insert;
                }
                KeyCode::Char('A') => {
                    self.move_end();
                    self.vim_mode = VimMode::Insert;
                }
                KeyCode::Char('h') | KeyCode::Left => self.move_left(),
                KeyCode::Char('l') | KeyCode::Right => self.move_right(),
                KeyCode::Char('k') | KeyCode::Up => self.history_prev(),
                KeyCode::Char('j') | KeyCode::Down => self.history_next(),
                KeyCode::Char('0') | KeyCode::Home => self.move_home(),
                KeyCode::Char('$') | KeyCode::End => self.move_end(),
                KeyCode::Char('x') | KeyCode::Delete => self.delete_forward(),
                KeyCode::Char('d') => {
                    if self.pending_vim_d {
                        self.clear();
                        self.pending_vim_d = false;
                    } else {
                        self.pending_vim_d = true;
                        return ComposerKeyOutcome::Handled;
                    }
                }
                KeyCode::Enter => return ComposerKeyOutcome::Submit,
                _ => {}
            }
            self.pending_vim_d = false;
            return ComposerKeyOutcome::Handled;
        }

        match key.code {
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.insert_newline();
                    ComposerKeyOutcome::Handled
                } else {
                    ComposerKeyOutcome::Submit
                }
            }
            KeyCode::Backspace => {
                self.backspace();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Delete => {
                self.delete_forward();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Left => {
                self.move_left();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Right => {
                self.move_right();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Home => {
                self.move_home();
                ComposerKeyOutcome::Handled
            }
            KeyCode::End => {
                self.move_end();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Up => {
                self.history_prev();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Down => {
                self.history_next();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_home();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_end();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.clear_to_start();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_prev_word();
                ComposerKeyOutcome::Handled
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.insert_char(ch);
                ComposerKeyOutcome::Handled
            }
            _ => ComposerKeyOutcome::Handled,
        }
    }

    pub fn active_slash_query(&self) -> Option<&str> {
        if self.buffer.starts_with('/') && !self.buffer.contains([' ', '\n']) {
            Some(self.buffer.as_str())
        } else {
            None
        }
    }

    pub fn active_at_query(&self) -> Option<(usize, String)> {
        let end_byte = self.byte_index_at_char(self.cursor_chars);
        let prefix = &self.buffer[..end_byte];
        let token_start = prefix
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix[token_start..];
        token
            .strip_prefix('@')
            .map(|q| (token_start, q.to_string()))
    }

    pub fn complete_at_mention(&mut self, selected_path: &str, attached: Option<AttachedFile>) {
        if let Some((token_start, _)) = self.active_at_query() {
            let end_byte = self.byte_index_at_char(self.cursor_chars);
            let replacement = format!("@{selected_path} ");
            self.buffer
                .replace_range(token_start..end_byte, &replacement);
            let new_end_byte = token_start + replacement.len();
            self.cursor_chars = self.buffer[..new_end_byte].chars().count();
        }
        if let Some(file) = attached
            && !self
                .attached_files
                .iter()
                .any(|f| f.display_label() == file.display_label())
        {
            self.attached_files.push(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vim_normal_and_insert_modes_and_double_escape_rewind() {
        let mut c = InputComposer::new();
        c.set_keymap(EditorKeymap::Vim);
        c.insert_str("hello world");
        // First Esc switches Vim Insert -> Normal
        assert_eq!(
            c.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ComposerKeyOutcome::Handled
        );
        assert_eq!(c.vim_mode, VimMode::Normal);
        // Second Esc within 500ms triggers DoubleEscapeRewind (`Esc Esc`)!
        assert_eq!(
            c.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ComposerKeyOutcome::DoubleEscapeRewind
        );
        // `dd` clears line in Vim Normal mode
        c.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        c.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(c.is_empty());
    }
}
