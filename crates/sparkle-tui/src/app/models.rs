//! The `/model` menu and model-name autocomplete.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, Completion, common_prefix};

impl App {
    pub(super) fn on_model_picker_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            self.model_picker = None;
            return;
        }
        if key.code == KeyCode::Esc {
            self.model_picker = None;
            return;
        }
        if key.code == KeyCode::Enter {
            let Some(id) = self
                .model_picker
                .as_ref()
                .and_then(|menu| menu.selected().map(|model| model.id.clone()))
            else {
                return;
            };
            match self.switch_model(&id) {
                Ok(()) => self.model_picker = None,
                Err(error) => self.notice = Some(error),
            }
            return;
        }
        let Some(menu) = &mut self.model_picker else { return };
        match key.code {
            KeyCode::Up => menu.move_by(-1),
            KeyCode::Down => menu.move_by(1),
            KeyCode::PageUp => menu.move_by(-10),
            KeyCode::PageDown => menu.move_by(10),
            KeyCode::Home => menu.move_by(isize::MIN),
            KeyCode::End => menu.move_by(isize::MAX),
            KeyCode::Backspace => menu.pop_filter(),
            KeyCode::Char(typed) if !control => menu.push_filter(typed.encode_utf8(&mut [0; 4])),
            _ => {}
        }
    }

    /// The model argument being typed after `/model `, when tab should complete it.
    pub fn typing_model_argument(&self) -> Option<&str> {
        let [line] = self.input.lines() else { return None };
        let rest = line.strip_prefix("/model ")?;
        let argument = rest.trim_start();
        (!argument.chars().any(char::is_whitespace)).then_some(argument)
    }

    /// Configured model IDs whose ID, wire name or alias starts with `prefix`.
    pub fn matching_models(&self, prefix: &str) -> Vec<&str> {
        let prefix = prefix.to_lowercase();
        self.models
            .iter()
            .filter(|model| {
                model.id.to_lowercase().starts_with(&prefix)
                    || model.wire_name.to_lowercase().starts_with(&prefix)
                    || model.aliases.iter().any(|alias| alias.to_lowercase().starts_with(&prefix))
            })
            .map(|model| model.id.as_str())
            .collect()
    }

    /// Completes a unique model, extends a shared prefix, then cycles through the matches.
    pub(super) fn complete_model_argument(&mut self) {
        let Some(typed) = self.typing_model_argument().map(str::to_string) else { return };
        let cycling = self.model_completion.take().filter(|state| state.current == typed);
        let seed = cycling.as_ref().map_or(typed.as_str(), |state| state.typed.as_str());
        let matches: Vec<String> =
            self.matching_models(seed).into_iter().map(str::to_string).collect();
        match matches.as_slice() {
            [] => self.notice = Some(format!("No model starts with {typed}")),
            [only] => self.set_input(&format!("/model {only}")),
            _ => {
                let names: Vec<&str> = matches.iter().map(String::as_str).collect();
                let shared = common_prefix(&names);
                if cycling.is_none() && shared.len() > typed.len() {
                    self.set_input(&format!("/model {shared}"));
                    return;
                }
                let index = cycling.as_ref().map_or(0, |state| state.index + 1) % matches.len();
                let current = matches[index].clone();
                self.model_completion = Some(Completion {
                    typed: seed.to_string(),
                    index,
                    current: current.clone(),
                });
                self.set_input(&format!("/model {current}"));
            }
        }
    }
}
