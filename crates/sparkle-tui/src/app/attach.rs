//! Attaching files to the next message, and reading attached text in parts when it is too large
//! for the context window.

use std::sync::Arc;
use std::time::Instant;

use sparkle_core::context::{compact_count, estimate_tokens, size_label, format_bytes};
use sparkle_core::digest::{self, Progress};
use sparkle_core::{Attachment, library, types::sniff_mime};

use crate::picker;

use super::{App, Fragment, Offer, Payload, Phase, Reading, StreamMessage};

/// The largest file `/attach` will read. Anything bigger is more than any window could take even
/// in parts, and would only fill memory.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// The commands that take a file path.
const ATTACH_COMMANDS: [&str; 2] = ["/attach ", "/load "];

impl App {
    /// `/attach PATH` adds a file to the next message, `/attach clear` drops what is attached,
    /// and `/attach` alone says what is attached.
    pub(super) fn attach_command(&mut self, argument: &str) {
        match argument {
            "" if self.attached_count() == 0 => {
                self.notice = Some("Usage: /attach PATH · tab completes the path".into());
            }
            "" => self.notice = Some(self.attached_summary()),
            "clear" | "off" => {
                let count = self.attached_count();
                self.fragments.clear();
                self.attachments.clear();
                self.notice = Some(match count {
                    0 => "Nothing was attached".to_string(),
                    1 => "Dropped the attached file".to_string(),
                    count => format!("Dropped {count} attached files"),
                });
            }
            path => {
                if let Err(error) = self.attach_file(path) {
                    self.notice = Some(error);
                }
            }
        }
    }

    fn attached_summary(&self) -> String {
        let mut names: Vec<String> = self
            .fragments
            .iter()
            .map(|fragment| format!("{} ({})", fragment.name, size_label(fragment.text.len())))
            .collect();
        let others = self.attachments.len();
        if others > 0 {
            names.push(format!("{others} image/PDF/audio file{}", if others == 1 { "" } else { "s" }));
        }
        format!("Attached: {} · /attach clear drops them", names.join(", "))
    }

    /// Reads a file for the next message: text as a named block the model can tell apart from
    /// the message, and images, PDFs and audio as attachments.
    fn attach_file(&mut self, path: &str) -> Result<(), String> {
        let file = library::expand_home(path);
        let metadata = std::fs::metadata(&file).map_err(|error| format!("Could not attach {path}: {error}"))?;
        if metadata.is_dir() {
            return Err(format!("{path} is a folder. Attach the files in it one at a time"));
        }
        if metadata.len() > MAX_FILE_BYTES {
            let size = format_bytes(metadata.len() as usize);
            return Err(format!("{path} is {size}, more than sparkle will attach"));
        }
        let bytes = std::fs::read(&file).map_err(|error| format!("Could not attach {path}: {error}"))?;
        let name = file.file_name().map_or_else(|| path.to_string(), |name| name.to_string_lossy().into_owned());

        if sniff_mime(&bytes).is_none()
            && let Ok(text) = String::from_utf8(bytes.clone())
        {
            let size = size_label(text.len());
            let block = format!("<file name=\"{name}\">\n{}\n</file>", text.trim_end());
            self.fragments.push(Fragment { name: name.clone(), text: block });
            self.notice = Some(self.attached_notice(&name, &size));
            return Ok(());
        }

        let attachment = Attachment::load(path, None, Some(&bytes)).map_err(|error| error.to_string())?;
        let Attachment::Inline { mime, .. } = &attachment else { unreachable!("files load inline") };
        let supported = ["image/", "audio/", "application/pdf"];
        if !supported.iter().any(|kind| mime.starts_with(kind)) {
            return Err(format!("{name} is not text, an image, a PDF or audio, so it cannot be attached"));
        }
        let size = format_bytes(bytes.len());
        self.notice = Some(format!("Attached {name} ({mime}, {size})"));
        self.attachments.push(attachment);
        Ok(())
    }

    /// What attaching a text file did, with a word on how it fits the context window.
    fn attached_notice(&self, name: &str, size: &str) -> String {
        let attached = format!("Attached {name}, {size}");
        let Some(window) = self.context_window.filter(|window| *window > 0) else {
            return attached;
        };
        let other_tokens = self.context_used().0.saturating_sub(estimate_tokens(self.attached_bytes()));
        if !digest::needs_parts(self.attached_bytes(), other_tokens, window) {
            return attached;
        }
        let parts = digest::part_count(&self.attached_text(), window);
        format!(
            "{attached}. Too large for the {}-token window, so it will be read in {parts} parts \
             when you send",
            compact_count(window),
        )
    }

    /// Everything attached as text, as one document.
    fn attached_text(&self) -> String {
        self.fragments.iter().map(|fragment| fragment.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn attached_name(&self) -> String {
        match self.fragments.as_slice() {
            [only] => only.name.clone(),
            fragments => {
                let names: Vec<&str> = fragments.iter().map(|fragment| fragment.name.as_str()).collect();
                names.join(", ")
            }
        }
    }

    /// The path being typed after `/attach`, when tab should complete it.
    pub fn typing_attach_path(&self) -> Option<(&'static str, &str)> {
        let [line] = self.input.lines() else { return None };
        ATTACH_COMMANDS
            .into_iter()
            .find_map(|command| line.strip_prefix(command).map(|path| (command, path)))
    }

    pub(super) fn complete_attach_path(&mut self) {
        let Some((command, typed)) = self.typing_attach_path() else { return };
        let completed = picker::complete_path(typed);
        if completed == typed {
            self.notice = Some(format!("Nothing to complete for {}", if typed.is_empty() { "." } else { typed }));
            return;
        }
        self.set_input(&format!("{command}{completed}"));
    }

    /// The question to ask before sending `text`, when the attached text is too large for the
    /// context window and would have to be read in parts.
    pub(super) fn parts_offer(&self, text: &str) -> Option<Offer> {
        let window = self.context_window.filter(|window| *window > 0)?;
        let bytes = self.attached_bytes();
        if bytes == 0 {
            return None;
        }
        let other_tokens = self.context_used().0.saturating_sub(estimate_tokens(bytes))
            + estimate_tokens(text.len());
        if !digest::needs_parts(bytes, other_tokens, window) {
            return None;
        }
        // Reading in parts cannot help when the rest of the conversation is what fills the window.
        if other_tokens * 100 >= window * 50 {
            return None;
        }
        let parts = digest::part_count(&self.attached_text(), window);
        Some(Offer { text: text.to_string(), name: self.attached_name(), bytes, parts, other_tokens })
    }

    /// Reads the files in parts on enter; anything else puts the message back to be edited.
    pub(super) fn answer_offer(&mut self, offer: Offer, accepted: bool) {
        if accepted {
            self.begin_reading(offer);
        } else {
            self.set_input(&offer.text);
            self.notice = Some("Not sent. The files are still attached; /attach clear drops them".into());
            self.restore_queued();
        }
    }

    fn begin_reading(&mut self, offer: Offer) {
        let Some(window) = self.context_window else { return };
        self.stop_title_request();
        self.started = Some(Instant::now());
        self.prompt_progress = None;
        self.retrying = None;
        self.generation += 1;
        self.phase = Phase::Reading;
        self.reading = Some(Reading { text: offer.text.clone(), name: offer.name.clone(), ..Reading::default() });

        let generation = self.generation;
        let sender = self.sender.clone();
        let provider = Arc::clone(&self.provider);
        let model = self.wire_model.clone();
        let options = self.options.clone();
        let document = self.attached_text();
        self.task = Some(tokio::spawn(async move {
            let reading = digest::Reading {
                provider: provider.as_ref(),
                model: &model,
                options: &options,
                request: &offer.text,
                window,
                other_tokens: offer.other_tokens,
            };
            let progress_sender = sender.clone();
            let result = reading
                .run(&offer.name, &document, |progress| {
                    let payload = Payload::ReadingProgress(progress);
                    let _ = progress_sender.send(StreamMessage { generation, payload });
                })
                .await;
            let _ = sender.send(StreamMessage { generation, payload: Payload::Read(result) });
        }));
    }

    pub(super) fn on_reading(&mut self, payload: Payload) {
        let Some(reading) = &mut self.reading else { return };
        match payload {
            Payload::ReadingProgress(Progress::Part { index, count, round }) => {
                if index == 0 {
                    // A new round reads the notes, so its count starts again.
                    reading.done = 0;
                    reading.notes_bytes = 0;
                }
                reading.part = Some((index, count, round));
                reading.part_started = Some(Instant::now());
                reading.thinking_bytes = 0;
                reading.writing_bytes = 0;
                reading.tail.clear();
                reading.retry = None;
                self.prompt_progress = None;
            }
            Payload::ReadingProgress(Progress::Prompt(progress)) => self.prompt_progress = Some(progress),
            Payload::ReadingProgress(Progress::Thinking(text)) => {
                reading.thinking_bytes += text.len();
                reading.retry = None;
                reading.push_tail(&text);
                self.prompt_progress = None;
            }
            Payload::ReadingProgress(Progress::Writing(text)) => {
                // The notes take over from the thinking that led to them.
                if reading.writing_bytes == 0 {
                    reading.tail.clear();
                }
                reading.writing_bytes += text.len();
                reading.retry = None;
                reading.push_tail(&text);
                self.prompt_progress = None;
            }
            Payload::ReadingProgress(Progress::Done { note_bytes, usage }) => {
                reading.done += 1;
                reading.notes_bytes += note_bytes;
                reading.usage.input_tokens += usage.input_tokens;
                reading.usage.output_tokens += usage.output_tokens;
            }
            Payload::ReadingProgress(Progress::Retrying { attempt, reason }) => {
                reading.retry = Some(format!("Sending the part again ({attempt}): {reason}"));
                self.prompt_progress = None;
            }
            Payload::Read(Ok(read)) => {
                let Some(reading) = self.stop_reading() else { return };
                self.total_usage.input_tokens += read.usage.input_tokens;
                self.total_usage.output_tokens += read.usage.output_tokens;
                self.send_now(reading.text, Some(read));
            }
            Payload::Read(Err(error)) => {
                let Some(reading) = self.stop_reading() else { return };
                self.set_input(&reading.text);
                self.notice = Some(format!("Could not read {} in parts, so nothing was sent: {error}", reading.name));
                self.restore_queued();
            }
            _ => {}
        }
    }

    /// Returns to idle and hands back the reading, if one was running.
    pub(super) fn stop_reading(&mut self) -> Option<Reading> {
        self.reading.as_ref()?;
        self.phase = Phase::Idle;
        self.started = None;
        self.prompt_progress = None;
        self.task = None;
        self.dirty = true;
        self.reading.take()
    }
}
