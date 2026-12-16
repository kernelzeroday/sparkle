//! Slash-command handling and prompt/persona selection.

use sparkle_core::context::size_label;
use sparkle_core::{Usage, library, personas};

use crate::picker::{ModelPicker, Picker};

use sparkle_core::journal;

/// Where text set with /system is kept so that new chats can start with it.
const CUSTOM_PROMPT_FILE: &str = "custom_prompt.md";

use super::{Action, App, COMMANDS, EFFORTS, Turn, new_input};

impl App {
    pub(super) fn cycle_effort(&mut self) {
        let current = self.options.effort.as_deref();
        let index = EFFORTS.iter().position(|effort| *effort == current).unwrap_or(0);
        let next = EFFORTS[(index + 1) % EFFORTS.len()];
        self.options.effort = next.map(str::to_string);
        self.notice = Some(format!("Reasoning effort: {}", next.unwrap_or("auto")));
    }

    pub(super) fn submit(&mut self) {
        let text = self.input.lines().join("\n");
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let text = text.to_string();
        self.input = new_input(&self.theme);
        self.remember_input(&text);
        if self.busy() {
            // Sent once the current reply finishes; up takes it back to change it.
            self.queued.push(text);
            return;
        }
        self.dispatch(text);
    }

    /// Runs a command or sends a message.
    pub(super) fn dispatch(&mut self, text: String) {
        self.scroll = 0;
        // A first word like /etc/hosts is a path in a message, not a command.
        let first_word = text.split_whitespace().next().unwrap_or("");
        if first_word.starts_with('/') && !first_word[1..].contains('/') {
            self.command(&text);
        } else {
            self.send(text);
        }
    }

    fn command(&mut self, text: &str) {
        let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let argument = argument.trim();
        match name {
            "/help" => {
                let mut help: Vec<String> =
                    COMMANDS.iter().map(|(name, about)| format!("{name:<10} {about}")).collect();
                help.push(String::new());
                help.push("enter send (queues while busy)   shift+enter or ctrl+j newline   esc stop".into());
                help.push("ctrl+t thinking   ctrl+o compaction summary   shift+tab effort".into());
                help.push("up/down recall sent messages   pgup/pgdn or shift+up/down scroll".into());
                help.push("tab complete commands and models   ctrl+c/d twice exit".into());
                self.turns.push(Turn::notice(help.join("\n")));
            }
            "/new" | "/clear" => {
                self.turns.clear();
                self.conversation_id = None;
                self.reset_title();
                self.total_usage = Usage::default();
                self.measured_context = None;
                self.reopen_journal();
                self.notice = Some("Started a new conversation".into());
            }
            "/quit" | "/exit" => self.should_quit = true,
            "/journal" => self.show_journal(argument),
            "/model" if argument.is_empty() => {
                self.model_picker = Some(ModelPicker::open(self.models.clone(), &self.model));
            }
            "/model" => {
                if let Err(error) = self.switch_model(argument) {
                    self.notice = Some(error);
                }
            }
            "/effort" => match argument {
                "auto" | "off" => {
                    self.options.effort = None;
                    self.notice = Some("Reasoning effort: auto".into());
                }
                "" => {
                    let effort = self.options.effort.as_deref().unwrap_or("auto");
                    self.notice = Some(format!("Reasoning effort: {effort}"));
                }
                value => {
                    self.options.effort = Some(value.to_string());
                    self.notice = Some(format!("Reasoning effort: {value}"));
                }
            },
            "/persona" => self.set_persona(argument),
            "/prompts" => self.prompts_command(argument),
            "/system" => {
                self.set_system((!argument.is_empty()).then(|| argument.to_string()), None);
                self.notice = Some(
                    if self.system.is_some() { "System prompt set" } else { "System prompt cleared" }
                        .into(),
                );
                self.remember_custom_prompt(argument);
            }
            "/prefill" => {
                self.prefill = (!argument.is_empty()).then(|| argument.to_string());
                self.notice = Some(
                    if self.prefill.is_some() {
                        "The next reply will continue from your text"
                    } else {
                        "Prefill cleared"
                    }
                    .into(),
                );
            }
            "/retry" => self.retry(),
            "/edit" => {
                if self.last_reply().is_some() {
                    self.action = Some(Action::EditLastReply);
                } else {
                    self.notice = Some("There is no reply to edit yet".into());
                }
            }
            "/compact" => self.begin_compaction(argument),
            "/attach" | "/load" => self.attach_command(argument),
            other => {
                // Keep what was typed so a mistyped command is not lost.
                let notice = format!("Unknown command {other}. Try /help");
                self.set_input(text);
                self.notice = Some(notice);
            }
        }
    }

    /// Resolves and activates a model, shared by `/model NAME` and the `/model` menu.
    pub(super) fn switch_model(&mut self, name: &str) -> Result<(), String> {
        let model = (self.resolver)(name)?;
        self.model = model.id;
        self.wire_model = model.wire_name;
        self.provider = model.provider;
        self.prompt_pack = model.prompt_pack;
        self.measured_context = None;
        self.request_context_window();
        self.notice = Some(if self.clear_unavailable_prompt() {
            format!("Switched to {}. Its red-team prompt was cleared", self.model)
        } else {
            format!("Switched to {}", self.model)
        });
        Ok(())
    }

    fn set_persona(&mut self, name: &str) {
        if name.is_empty() {
            let names: Vec<&str> = personas::PERSONAS.iter().map(|persona| persona.name).collect();
            self.notice = Some(format!("Personas: {}", names.join(", ")));
        } else if name == "off" {
            self.set_system(None, None);
            self.notice = Some("Persona cleared".into());
            self.remember_prompt(None);
        } else if let Some(persona) = personas::find(name) {
            self.set_system(Some(persona.prompt.to_string()), Some(persona.name.to_string()));
            self.notice = Some(format!("Persona: {}", persona.name));
            self.remember_prompt(Some(persona.name));
        } else {
            self.notice = Some(format!("Unknown persona '{name}'"));
        }
    }

    /// Red-team prompts only run on local models, so they do not follow a switch to a remote one.
    pub(super) fn clear_unavailable_prompt(&mut self) -> bool {
        let Some(name) = self.persona.as_deref().filter(|name| name.starts_with("redteam/")) else {
            return false;
        };
        if library::load(name, self.prompt_pack.as_deref()).is_ok() {
            return false;
        }
        self.set_system(None, None);
        true
    }

    pub(super) fn prompts_command(&mut self, argument: &str) {
        let (verb, rest) = argument.split_once(char::is_whitespace).unwrap_or((argument, ""));
        match (verb, rest.trim()) {
            ("", _) => {
                let pack = self.prompt_pack.as_deref();
                self.picker = Some(Picker::open(self.persona.as_deref(), pack));
            }
            ("file", "") => {
                let pack = self.prompt_pack.as_deref();
                let mut picker = Picker::open(self.persona.as_deref(), pack);
                picker.path = Some(String::new());
                self.picker = Some(picker);
            }
            ("file", path) => {
                if let Err(error) = self.choose_file(path, false) {
                    self.notice = Some(error);
                }
            }
            ("default", "") => {
                let current = self.default_prompt.as_deref().unwrap_or("none");
                self.notice = Some(format!("Default system prompt: {current}"));
            }
            ("default", name) => {
                if let Err(error) = self.set_default_prompt(name) {
                    self.notice = Some(error);
                }
            }
            _ => self.report_prompt(argument),
        }
    }

    /// Switches prompt from a command, where any problem belongs on the notice line.
    fn report_prompt(&mut self, name: &str) {
        if let Err(error) = self.use_prompt(name) {
            self.notice = Some(error);
        }
    }

    /// Makes a named prompt or file the system prompt, and says how it fits the model.
    pub(super) fn use_prompt(&mut self, name: &str) -> Result<(), String> {
        if name == library::OFF {
            self.set_system(None, None);
            self.notice = Some("System prompt cleared".into());
            self.remember_prompt(None);
            return Ok(());
        }
        let pack = self.prompt_pack.as_deref();
        let loaded = library::load(name, pack).map_err(|error| error.to_string())?;
        self.apply_prompt(loaded);
        self.remember_prompt(Some(name));
        Ok(())
    }

    /// Makes the prompt just chosen the one new chats start with, so a choice lasts between
    /// sessions; `None` means the chat now has none. Only a failure is worth a notice.
    pub(super) fn remember_prompt(&mut self, name: Option<&str>) {
        let Some(file) = self.default_prompt_file.clone() else { return };
        let stored = match name {
            Some(name) => match library::storable_name(name, self.prompt_pack.as_deref()) {
                Ok(stored) => Some(stored),
                Err(error) => {
                    self.notice = Some(format!("Could not remember the prompt: {error}"));
                    return;
                }
            },
            None => None,
        };
        if stored == self.default_prompt {
            return;
        }
        match library::save_default(&file, stored.as_deref()) {
            Ok(()) => self.default_prompt = stored,
            Err(error) => self.notice = Some(format!("Could not remember the prompt: {error}")),
        }
    }

    /// Text typed with /system has no name to remember, so it is kept in a file beside the
    /// saved default and that file is remembered instead.
    fn remember_custom_prompt(&mut self, text: &str) {
        if text.is_empty() {
            self.remember_prompt(None);
            return;
        }
        let Some(dir) = self.default_prompt_file.as_ref().and_then(|file| file.parent()) else {
            return;
        };
        let file = dir.join(CUSTOM_PROMPT_FILE);
        match std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&file, text)) {
            Ok(()) => self.remember_prompt(Some(&file.to_string_lossy())),
            Err(error) => self.notice = Some(format!("Could not remember the prompt: {error}")),
        }
    }

    pub(super) fn apply_prompt(&mut self, loaded: library::Loaded) {
        let size = size_label(loaded.text.len());
        self.set_system(Some(loaded.text), Some(loaded.label.clone()));
        self.notice = Some(match self.context_warning() {
            Some((_, warning)) => format!("{}: {warning}", loaded.label),
            None => format!("System prompt: {}, {size}", loaded.label),
        });
    }

    /// Saves the prompt new chats start with. `off` removes the saved default.
    pub(super) fn set_default_prompt(&mut self, name: &str) -> Result<(), String> {
        let Some(file) = self.default_prompt_file.clone() else {
            return Err("The default system prompt cannot be saved here".into());
        };
        let stored = if name == library::OFF {
            None
        } else {
            let pack = self.prompt_pack.as_deref();
            Some(library::storable_name(name, pack).map_err(|error| error.to_string())?)
        };
        library::save_default(&file, stored.as_deref()).map_err(|error| error.to_string())?;
        self.notice = Some(match &stored {
            Some(name) => format!("New chats will start with {name}"),
            None => "New chats will start without a default system prompt".into(),
        });
        self.default_prompt = stored;
        Ok(())
    }


    /// Lets the person read the model's journals or give one a fresh page. Reading them is their
    /// choice; nothing here is shown in the conversation unless they ask.
    fn show_journal(&mut self, argument: &str) {
        match argument {
            "on" => return self.switch_journal(true),
            "off" => return self.switch_journal(false),
            _ => {}
        }
        let Some(shelf) = self.journal.as_ref().or(self.journal_off.as_ref()) else {
            self.notice = Some("The journal is off in this chat".into());
            return;
        };
        let (command, name) = argument.split_once(' ').unwrap_or((argument, ""));
        match command {
            "" => {
                let desk = shelf.desk();
                let mut lines = Vec::new();
                for name in &desk {
                    lines.extend(journal_listing(shelf, name, true));
                }
                let shelved = shelf.shelved();
                if !shelved.is_empty() {
                    lines.push(format!("On the shelf: {}", shelved.join(", ")));
                }
                if lines.is_empty() {
                    lines.push("Her desk and shelf are empty".into());
                }
                self.turns.push(Turn::notice(lines.join("\n")));
            }
            "clear" => {
                let books = shelf.books();
                let name = match (journal::book_name(name), books.as_slice()) {
                    (Some(name), _) => name,
                    (None, [only]) => only.clone(),
                    (None, _) => {
                        self.notice = Some(format!("Say which to clear: /journal clear <{}>", books.join("|")));
                        return;
                    }
                };
                if !books.contains(&name) {
                    self.notice = Some(format!("There is no journal called \"{name}\""));
                    return;
                }
                self.notice = Some(match shelf.book(&name).clear_pages() {
                    Ok(count) => format!(
                        "Took {count} notes off the current pages of \"{name}\"; they stay in the book. \
                         Open chats keep what they started with"
                    ),
                    Err(error) => format!("Could not clear \"{name}\": {error}"),
                });
            }
            "path" => self.notice = Some(shelf.dir().display().to_string()),
            _ => match journal::book_name(argument).filter(|name| shelf.books().contains(name)) {
                Some(name) => {
                    let open = shelf.desk().contains(&name);
                    self.turns.push(Turn::notice(journal_listing(shelf, &name, open).join("\n")));
                }
                None => self.notice = Some("Usage: /journal [name|on|off|clear [name]|path]".into()),
            },
        }
    }

    /// Switches the journal on or off for this chat. It takes effect on the next request: her
    /// notes join or leave the system prompt, and she keeps notes only while it is on.
    fn switch_journal(&mut self, on: bool) {
        if on == self.journal.is_some() {
            self.notice = Some(format!("The journal is already {}", if on { "on" } else { "off" }));
            return;
        }
        let (from, to) = if on {
            (&mut self.journal_off, &mut self.journal)
        } else {
            (&mut self.journal, &mut self.journal_off)
        };
        let Some(journal) = from.take() else {
            self.notice = Some("There is no journal in this chat".into());
            return;
        };
        *to = Some(journal);
        self.reopen_journal();
        self.measured_context = None;
        self.notice = Some(if on { "Journal on" } else { "Journal off" }.into());
    }
}

/// A journal's current pages as the person reads them, headed by its name and whether it lies
/// open, with a count of the notes resting off the current pages.
fn journal_listing(shelf: &journal::Shelf, name: &str, open: bool) -> Vec<String> {
    let book = shelf.book(name);
    let entries = book.entries();
    let place = if open { "open" } else { "on the shelf" };
    let count = match entries.len() {
        0 => "no current notes".to_string(),
        1 => "1 note".to_string(),
        count => format!("{count} notes"),
    };
    let mut lines = vec![format!("Journal \"{name}\", {place}, {count}:")];
    lines.extend(entries.iter().map(|entry| format!("  {}", journal::describe(entry))));
    let resting = book.resting();
    if resting > 0 {
        lines.push(format!("  ({resting} more off the current pages, still in the book)"));
    }
    lines
}
