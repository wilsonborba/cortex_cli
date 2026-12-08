//! One keyboard choice list for action approvals (Cortex 1.7) and for the
//! decisions the model asks the user to make (Cortex 1.8).
//!
//! The list has no authority. It only turns keys into an outcome, and the chat
//! controller decides what the outcome does.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The longest instruction the user can type into a choice list.
pub const MAX_CHOICE_TEXT_CHARS: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceOutcome {
    /// The index of the chosen option.
    Chosen(usize),
    /// The text typed for the option that takes an instruction.
    Typed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoicePrompt {
    options: Vec<String>,
    selected: usize,
    /// The option that opens a one line text entry.
    text_option: Option<usize>,
    /// Letter keys that choose an option directly (lower case).
    shortcuts: Vec<(char, usize)>,
    typing: bool,
    text: String,
}

impl ChoicePrompt {
    pub fn new(options: Vec<String>, text_option: Option<usize>) -> Self {
        let text_option = text_option.filter(|index| *index < options.len());
        Self {
            options,
            selected: 0,
            text_option,
            shortcuts: Vec::new(),
            typing: false,
            text: String::new(),
        }
    }

    /// The approval list. `Y` and `N` keep working as before.
    pub fn approval() -> Self {
        let mut prompt = Self::new(
            vec![
                "Yes, allow once".into(),
                "No".into(),
                "No, and tell Cortex what to do instead".into(),
            ],
            Some(2),
        );
        prompt.shortcuts = vec![('y', 0), ('n', 1)];
        prompt
    }

    /// The decision list (Cortex 1.8): the recommended option first, then
    /// the alternative, then a typed instruction. Digits, arrows and Enter
    /// choose; there are no letter shortcuts, because the options are text
    /// from the model.
    pub fn decision(recommended: &str, alternative: &str) -> Self {
        Self::new(
            vec![
                format!("{recommended} (Recommended)"),
                alternative.to_owned(),
                "Give a different instruction".into(),
            ],
            Some(2),
        )
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn is_typing(&self) -> bool {
        self.typing
    }

    /// Applies one key. `None` means the list changed or ignored the key.
    pub fn key(&mut self, key: KeyEvent) -> Option<ChoiceOutcome> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        if self.typing {
            match key.code {
                KeyCode::Esc => self.typing = false,
                KeyCode::Backspace => {
                    self.text.pop();
                }
                KeyCode::Enter => {
                    let text = self.text.trim();
                    if !text.is_empty() {
                        return Some(ChoiceOutcome::Typed(text.to_owned()));
                    }
                }
                KeyCode::Char(character)
                    if !character.is_control()
                        && self.text.chars().count() < MAX_CHOICE_TEXT_CHARS =>
                {
                    self.text.push(character);
                }
                _ => {}
            }
            return None;
        }
        let count = self.options.len();
        if count == 0 {
            return None;
        }
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                self.selected = (self.selected + count - 1) % count;
                None
            }
            KeyCode::Down | KeyCode::Tab => {
                self.selected = (self.selected + 1) % count;
                None
            }
            KeyCode::Enter => self.choose(self.selected),
            KeyCode::Char(character) => {
                if let Some(index) = character
                    .to_digit(10)
                    .and_then(|digit| (digit as usize).checked_sub(1))
                    .filter(|index| *index < count)
                {
                    return self.choose(index);
                }
                let lower = character.to_ascii_lowercase();
                let index = self
                    .shortcuts
                    .iter()
                    .find(|(key, _)| *key == lower)
                    .map(|(_, index)| *index)?;
                self.choose(index)
            }
            _ => None,
        }
    }

    fn choose(&mut self, index: usize) -> Option<ChoiceOutcome> {
        self.selected = index;
        if self.text_option == Some(index) {
            self.typing = true;
            return None;
        }
        Some(ChoiceOutcome::Chosen(index))
    }

    /// Plain panel lines. The panel painter colours the selected row and the
    /// key hint.
    pub fn lines(&self, columns: usize, height: usize) -> Vec<String> {
        let width = columns.saturating_sub(1);
        if !self.typing && (columns < 24 || height < 8) && !self.shortcuts.is_empty() {
            // Too small for the list: the shortcut keys still work.
            return self
                .shortcuts
                .iter()
                .filter_map(|(key, index)| {
                    let option = self.options.get(*index)?;
                    let word = option.split(',').next().unwrap_or(option);
                    Some(clip(
                        &format!("{} {}", key.to_ascii_uppercase(), word.to_lowercase()),
                        width,
                    ))
                })
                .collect();
        }
        if self.typing {
            let label = self
                .text_option
                .and_then(|index| self.options.get(index))
                .map(String::as_str)
                .unwrap_or("Instruction");
            let room = width.saturating_sub(7).max(1);
            let chars = self.text.chars().collect::<Vec<_>>();
            let shown = chars[chars.len().saturating_sub(room)..]
                .iter()
                .collect::<String>();
            let mut lines = vec![
                clip(&format!("    {label}:"), width),
                clip(&format!("    > {shown}█"), width),
            ];
            if height >= 12 {
                lines.push("    Enter send · Esc back".into());
            }
            return lines;
        }
        let mut lines = self
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let marker = if index == self.selected { '❯' } else { ' ' };
                clip(&format!("    {marker} {}. {option}", index + 1), width)
            })
            .collect::<Vec<_>>();
        if columns < 24 || height < 8 {
            // Too small for the list and no letter keys: show the selected
            // option only. Arrows, digits and Enter still work.
            return self
                .options
                .get(self.selected)
                .map(|option| vec![clip(&format!("❯ {}. {option}", self.selected + 1), width)])
                .unwrap_or_default();
        }
        if height >= 12 {
            let mut hint = String::from("    ↑↓ move · Enter choose");
            for (key, index) in &self.shortcuts {
                if let Some(option) = self.options.get(*index) {
                    let word = option.split(',').next().unwrap_or(option);
                    hint.push_str(&format!(" · {} {}", key.to_ascii_uppercase(), word));
                }
            }
            lines.push(clip(&hint, width));
        }
        lines
    }
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut clipped = text
        .chars()
        .take(width.saturating_sub(1))
        .collect::<String>();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(prompt: &mut ChoicePrompt, code: KeyCode) -> Option<ChoiceOutcome> {
        prompt.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn arrows_move_and_enter_chooses_the_selected_option() {
        let mut prompt = ChoicePrompt::approval();
        assert_eq!(prompt.selected(), 0);
        assert_eq!(press(&mut prompt, KeyCode::Down), None);
        assert_eq!(prompt.selected(), 1);
        assert_eq!(press(&mut prompt, KeyCode::Up), None);
        assert_eq!(press(&mut prompt, KeyCode::Up), None);
        assert_eq!(prompt.selected(), 2, "Up wraps to the last option");
        assert_eq!(press(&mut prompt, KeyCode::Down), None);
        assert_eq!(press(&mut prompt, KeyCode::Down), None);
        assert_eq!(
            press(&mut prompt, KeyCode::Enter),
            Some(ChoiceOutcome::Chosen(1))
        );
    }

    #[test]
    fn y_n_and_digits_choose_directly() {
        for (code, expected) in [
            (KeyCode::Char('y'), 0),
            (KeyCode::Char('Y'), 0),
            (KeyCode::Char('n'), 1),
            (KeyCode::Char('N'), 1),
            (KeyCode::Char('1'), 0),
            (KeyCode::Char('2'), 1),
        ] {
            let mut prompt = ChoicePrompt::approval();
            assert_eq!(
                press(&mut prompt, code),
                Some(ChoiceOutcome::Chosen(expected))
            );
        }
        let mut prompt = ChoicePrompt::approval();
        assert_eq!(press(&mut prompt, KeyCode::Char('9')), None);
        assert_eq!(press(&mut prompt, KeyCode::Char('x')), None);
        let control = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(prompt.key(control), None, "Ctrl keys stay with the chat");
    }

    #[test]
    fn the_instruction_option_takes_text_and_esc_goes_back() {
        let mut prompt = ChoicePrompt::approval();
        assert_eq!(press(&mut prompt, KeyCode::Char('3')), None);
        assert!(prompt.is_typing());
        assert_eq!(press(&mut prompt, KeyCode::Enter), None, "empty text waits");
        for character in "use rgx".chars() {
            press(&mut prompt, KeyCode::Char(character));
        }
        press(&mut prompt, KeyCode::Backspace);
        press(&mut prompt, KeyCode::Backspace);
        for character in "g instead".chars() {
            press(&mut prompt, KeyCode::Char(character));
        }
        // Y and N are text while typing.
        press(&mut prompt, KeyCode::Char('n'));
        assert_eq!(
            press(&mut prompt, KeyCode::Enter),
            Some(ChoiceOutcome::Typed("use rg insteadn".into()))
        );

        let mut prompt = ChoicePrompt::approval();
        press(&mut prompt, KeyCode::Char('3'));
        press(&mut prompt, KeyCode::Char('a'));
        assert_eq!(press(&mut prompt, KeyCode::Esc), None);
        assert!(!prompt.is_typing());
        assert_eq!(
            press(&mut prompt, KeyCode::Char('y')),
            Some(ChoiceOutcome::Chosen(0))
        );
    }

    #[test]
    fn the_decision_list_recommends_option_one_and_takes_an_instruction() {
        let mut prompt = ChoicePrompt::decision("Keep SQLite", "Move to Postgres");
        let lines = prompt.lines(80, 24);
        assert_eq!(lines[0], "    ❯ 1. Keep SQLite (Recommended)");
        assert_eq!(lines[1], "      2. Move to Postgres");
        assert_eq!(lines[2], "      3. Give a different instruction");
        assert_eq!(lines[3], "    ↑↓ move · Enter choose");
        assert_eq!(
            press(&mut prompt, KeyCode::Enter),
            Some(ChoiceOutcome::Chosen(0))
        );
        let mut prompt = ChoicePrompt::decision("Keep SQLite", "Move to Postgres");
        assert_eq!(
            press(&mut prompt, KeyCode::Char('2')),
            Some(ChoiceOutcome::Chosen(1))
        );
        // Letters are not shortcuts here: Y and N do nothing.
        let mut prompt = ChoicePrompt::decision("Keep SQLite", "Move to Postgres");
        assert_eq!(press(&mut prompt, KeyCode::Char('y')), None);
        assert_eq!(press(&mut prompt, KeyCode::Char('n')), None);
        press(&mut prompt, KeyCode::Up);
        assert_eq!(press(&mut prompt, KeyCode::Enter), None);
        assert!(prompt.is_typing());
        for character in "use DuckDB".chars() {
            press(&mut prompt, KeyCode::Char(character));
        }
        assert_eq!(
            press(&mut prompt, KeyCode::Enter),
            Some(ChoiceOutcome::Typed("use DuckDB".into()))
        );
        // A small terminal shows the selected option only.
        let mut prompt = ChoicePrompt::decision("Keep SQLite", "Move to Postgres");
        press(&mut prompt, KeyCode::Down);
        assert_eq!(prompt.lines(80, 5), vec!["❯ 2. Move to Postgres"]);
        assert_eq!(prompt.lines(20, 24), vec!["❯ 2. Move to Postg…"]);
    }

    #[test]
    fn lines_mark_the_selection_and_fit_the_terminal() {
        let mut prompt = ChoicePrompt::approval();
        press(&mut prompt, KeyCode::Down);
        let lines = prompt.lines(80, 24);
        assert_eq!(lines[0], "      1. Yes, allow once");
        assert_eq!(lines[1], "    ❯ 2. No");
        assert_eq!(lines[2], "      3. No, and tell Cortex what to do instead");
        assert_eq!(lines[3], "    ↑↓ move · Enter choose · Y Yes · N No");
        assert_eq!(prompt.lines(80, 8).len(), 3, "no hint on short terminals");
        assert_eq!(prompt.lines(12, 5), vec!["Y yes", "N no"]);
        assert_eq!(prompt.lines(80, 5), vec!["Y yes", "N no"]);
        for line in prompt.lines(30, 24) {
            assert!(line.chars().count() <= 29, "{line}");
        }
        press(&mut prompt, KeyCode::Char('3'));
        for character in "x".repeat(200).chars() {
            press(&mut prompt, KeyCode::Char(character));
        }
        let typing = prompt.lines(40, 24);
        assert_eq!(typing[0], "    No, and tell Cortex what to do ins…");
        assert!(typing[1].ends_with("x█") && typing[1].chars().count() <= 39);
        assert_eq!(typing[2], "    Enter send · Esc back");
    }
}
