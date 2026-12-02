//! The `command-prompt` line in the status bar: editing keys, history, and
//! templates (`command-prompt -p name 'rename-window -- %%'`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vtx_core::ipc::StyledStatus;

/// State of the prompt while it is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptState {
    pub label: String,
    pub text: String,
    pub template: Option<String>,
    /// Index into the history while browsing it with Up/Down.
    pub history_pos: Option<usize>,
}

/// What a key pressed in the prompt asks the client to do.
#[derive(Debug, PartialEq, Eq)]
pub enum PromptOutcome {
    /// Still editing; redraw the prompt.
    Edit,
    /// Closed without running anything.
    Cancel,
    /// Closed; run this command line (possibly empty).
    Run(String),
}

impl PromptState {
    pub fn new(label: impl Into<String>, initial: impl Into<String>, template: Option<String>) -> Self {
        PromptState { label: label.into(), text: initial.into(), template, history_pos: None }
    }

    /// The copy-mode search prompts (`/`, `?`).
    pub fn search(backward: bool) -> Self {
        let (label, cmd) = if backward {
            ("(search up) ", "search-backward")
        } else {
            ("(search down) ", "search-forward")
        };
        Self::new(label, "", Some(format!("send-keys -X {cmd} %%")))
    }

    /// The status bar to show in place of the real one.
    pub fn status(&self, like: &StyledStatus) -> StyledStatus {
        StyledStatus::simple(
            &format!("{}{}_", self.label, self.text),
            like.left.first().map(|s| s.fg).unwrap_or(like.bg),
            like.bg,
        )
    }

    /// The command line to run for the current text.
    pub fn command_line(&self) -> String {
        match &self.template {
            None => self.text.clone(),
            Some(t) => {
                let q = vtx_core::command::quote(&self.text);
                t.replace("'%%'", &q).replace("\"%%\"", &q).replace("%%", &q).replace("%1", &q)
            }
        }
    }

    /// Insert pasted text (newlines would end the line, so they become spaces).
    pub fn paste(&mut self, text: &str) {
        self.text.push_str(&text.replace(['\r', '\n'], " "));
    }

    /// Handle a key. Plain command lines that run are added to `history`.
    pub fn handle_key(&mut self, key: &KeyEvent, history: &mut Vec<String>) -> PromptOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return PromptOutcome::Cancel,
            KeyCode::Char('c') if ctrl => return PromptOutcome::Cancel,
            KeyCode::Backspace if self.text.is_empty() => return PromptOutcome::Cancel,
            KeyCode::Backspace => {
                self.text.pop();
            }
            KeyCode::Char('u') if ctrl => self.text.clear(),
            KeyCode::Char('w') if ctrl => {
                let trimmed = self.text.trim_end().len();
                self.text.truncate(trimmed);
                let cut = self.text.rfind(' ').map(|i| i + 1).unwrap_or(0);
                self.text.truncate(cut);
            }
            KeyCode::Up if !history.is_empty() => {
                let i = self.history_pos.map(|i| i.saturating_sub(1)).unwrap_or(history.len() - 1);
                self.history_pos = Some(i);
                self.text = history[i].clone();
            }
            KeyCode::Down => match self.history_pos {
                Some(i) if i + 1 < history.len() => {
                    self.history_pos = Some(i + 1);
                    self.text = history[i + 1].clone();
                }
                _ => {
                    self.history_pos = None;
                    self.text.clear();
                }
            },
            KeyCode::Enter => {
                if self.template.is_none() && !self.text.trim().is_empty() && history.last() != Some(&self.text) {
                    history.push(self.text.clone());
                }
                return PromptOutcome::Run(self.command_line());
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => self.text.push(c),
            _ => {}
        }
        PromptOutcome::Edit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_str(p: &mut PromptState, s: &str, h: &mut Vec<String>) {
        for c in s.chars() {
            assert_eq!(p.handle_key(&key(KeyCode::Char(c)), h), PromptOutcome::Edit);
        }
    }

    #[test]
    fn enter_runs_and_records_history() {
        let mut h = Vec::new();
        let mut p = PromptState::new(":", "", None);
        type_str(&mut p, "new-window", &mut h);
        assert_eq!(p.handle_key(&key(KeyCode::Enter), &mut h), PromptOutcome::Run("new-window".into()));
        assert_eq!(h, vec!["new-window"]);
        // Up recalls it in a fresh prompt; Down past the end clears.
        let mut p = PromptState::new(":", "", None);
        p.handle_key(&key(KeyCode::Up), &mut h);
        assert_eq!(p.text, "new-window");
        p.handle_key(&key(KeyCode::Down), &mut h);
        assert_eq!(p.text, "");
    }

    #[test]
    fn templates_quote_the_text_and_skip_history() {
        let mut h = Vec::new();
        let mut p = PromptState::new("(rename-window) ", "", Some("rename-window -- '%%'".into()));
        type_str(&mut p, "my win", &mut h);
        assert_eq!(p.handle_key(&key(KeyCode::Enter), &mut h), PromptOutcome::Run("rename-window -- 'my win'".into()));
        assert!(h.is_empty());
        let mut s = PromptState::search(false);
        s.paste("foo\n");
        assert_eq!(s.command_line(), "send-keys -X search-forward 'foo '");
    }

    #[test]
    fn editing_keys() {
        let mut h = Vec::new();
        let mut p = PromptState::new(":", "split-window -h", None);
        p.handle_key(&KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL), &mut h);
        assert_eq!(p.text, "split-window ");
        p.handle_key(&KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut h);
        assert_eq!(p.text, "");
        // Backspace on an empty line closes the prompt, as in tmux.
        assert_eq!(p.handle_key(&key(KeyCode::Backspace), &mut h), PromptOutcome::Cancel);
        assert_eq!(p.handle_key(&key(KeyCode::Esc), &mut h), PromptOutcome::Cancel);
    }
}
