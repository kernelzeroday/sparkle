//! Reading a document too large for the context window: it is split into parts that fit, the
//! model writes notes on each part with the person's request in view, and the notes stand in for
//! the document. Notes that are still too large are read again the same way.

use futures_util::StreamExt;

use crate::context::{compact_count, estimate_tokens};
use crate::{ChatRequest, Message, Options, PromptProgress, Provider, Role, StreamEvent, Usage};

/// The most times notes are read again before giving up.
pub const MAX_ROUNDS: usize = 3;

/// How many times one part is sent again after a passing failure.
const PART_RETRIES: u32 = 2;

/// The share of the window, in percent, a request may fill before the document is read in parts,
/// leaving the rest for the reply.
const FIT_PERCENT: u64 = 90;

/// The share of the window, in percent, one part may take. Token estimates are rough, and the
/// model needs room for its notes, so parts stay well under the window.
const PART_PERCENT: u64 = 45;

/// The share of the window, in percent, all the notes together should fit in.
const NOTES_PERCENT: u64 = 50;

/// The fewest words each part's notes are asked to keep to, however many parts there are.
const MIN_NOTE_WORDS: u64 = 150;

/// Whether a document of `document_bytes`, sent with `other_tokens` of everything else, leaves
/// too little of the window for a reply.
pub fn needs_parts(document_bytes: usize, other_tokens: u64, window: u64) -> bool {
    let total = u128::from(estimate_tokens(document_bytes) + other_tokens);
    window > 0 && total * 100 > u128::from(window) * u128::from(FIT_PERCENT)
}

/// The largest part, in bytes, for a window of `window` tokens.
pub fn part_bytes(window: u64) -> usize {
    // Dense text such as code runs closer to three bytes a token than four.
    (window * PART_PERCENT / 100 * 3).max(1024) as usize
}

/// How many parts `text` will be read in.
pub fn part_count(text: &str, window: u64) -> usize {
    split(text, part_bytes(window)).len()
}

/// Splits `text` into parts of at most `max_bytes`, ending each at a line break where it can and
/// never inside a character.
pub fn split(text: &str, max_bytes: usize) -> Vec<&str> {
    let max_bytes = max_bytes.max(4);
    let mut parts = Vec::new();
    let mut rest = text;
    while rest.len() > max_bytes {
        let limit = rest.floor_char_boundary(max_bytes);
        let end = match rest[..limit].rfind('\n') {
            // A break too early would leave a sliver; a hard cut is better.
            Some(newline) if newline + 1 >= limit / 2 => newline + 1,
            _ => limit,
        };
        parts.push(&rest[..end]);
        rest = &rest[end..];
    }
    if !rest.is_empty() || parts.is_empty() {
        parts.push(rest);
    }
    parts
}

/// The request for notes on one part.
pub fn part_request(
    model: &str,
    options: Options,
    name: &str,
    request: &str,
    (index, count): (usize, usize),
    note_words: u64,
    part: &str,
) -> ChatRequest {
    let request = match request.trim() {
        "" => "(none given; keep whatever a reader would most likely need)".to_string(),
        text => text.to_string(),
    };
    let text = format!(
        "You are reading {name} in {count} parts because it is too large to read at once. This \
         is part {number} of {count}. Write notes on this part that will stand in for it when \
         the request below is answered; the part itself will not be seen again. Keep everything \
         the request needs, with exact names, numbers, quotes, code, paths and errors where they \
         matter, and note briefly what else the part covers. Do not answer the request yet. Keep \
         the notes under about {note_words} words and reply with only the notes.\n\n\
         The request:\n{request}\n\n<part number=\"{number}\">\n{part}\n</part>",
        number = index + 1,
    );
    let messages = vec![Message::new(Role::User, text)];
    ChatRequest { model: model.to_string(), messages, options, schema: None, stream: true }
}

/// How many words each part's notes should keep to, so that all of them fit together.
pub fn note_words(window: u64, other_tokens: u64, count: usize) -> u64 {
    let room = (window * NOTES_PERCENT / 100).saturating_sub(other_tokens);
    // About three quarters of a word per token.
    (room / count.max(1) as u64 * 3 / 4).max(MIN_NOTE_WORDS)
}

/// The text sent in place of the document.
pub fn stand_in(name: &str, document_bytes: usize, parts: usize, notes: &[String]) -> String {
    let size = compact_count(estimate_tokens(document_bytes));
    let mut text = format!(
        "[sparkle: {name} (~{size} tokens) was too large for the context window, so it was read \
         in {parts} part{} and these notes stand in for it. Say so if the answer needs something \
         the notes may have left out.]",
        if parts == 1 { "" } else { "s" },
    );
    for (index, note) in notes.iter().enumerate() {
        text.push_str(&format!("\n\n<notes part=\"{}\">\n{}\n</notes>", index + 1, note.trim()));
    }
    text
}

/// What the reading is doing, for showing progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Starting part `index` (from zero) of `count`, in reading round `round` (from one).
    Part { index: usize, count: usize, round: usize },
    /// The server's progress through the current part.
    Prompt(PromptProgress),
    /// More of the model's thinking about the current part.
    Thinking(String),
    /// More of the notes on the current part.
    Writing(String),
    /// The current part is done: how long its notes are, and what it cost.
    Done { note_bytes: usize, usage: Usage },
    /// The current part failed for a passing reason and is being sent again.
    Retrying { attempt: u32, reason: String },
}

/// The finished reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digest {
    /// The text to send in place of the document.
    pub text: String,
    /// Parts in the first round, which is how the document itself was read.
    pub parts: usize,
    pub rounds: usize,
    pub usage: Usage,
}

/// Everything a reading needs besides the document.
pub struct Reading<'a> {
    pub provider: &'a dyn Provider,
    pub model: &'a str,
    pub options: &'a Options,
    /// What the person asked, so the notes keep what it needs.
    pub request: &'a str,
    /// The context window in tokens.
    pub window: u64,
    /// Tokens the rest of the request takes: system prompt, history and the message.
    pub other_tokens: u64,
}

impl Reading<'_> {
    /// Reads `document` in parts until the notes fit, reporting progress as it goes.
    pub async fn run(
        &self,
        name: &str,
        document: &str,
        mut progress: impl FnMut(Progress),
    ) -> Result<Digest, String> {
        let mut usage = Usage::default();
        let mut current = document.to_string();
        let mut current_name = name.to_string();
        let mut first_parts = 0;
        for round in 1..=MAX_ROUNDS {
            let parts = split(&current, part_bytes(self.window));
            let count = parts.len();
            if round == 1 {
                first_parts = count;
            }
            let words = note_words(self.window, self.other_tokens, count);
            let mut notes = Vec::with_capacity(count);
            for (index, part) in parts.iter().enumerate() {
                progress(Progress::Part { index, count, round });
                let request = part_request(
                    self.model,
                    self.options.clone(),
                    &current_name,
                    self.request,
                    (index, count),
                    words,
                    part,
                );
                let (note, used) = self.read_part(&request, &mut progress).await.map_err(|error| {
                    format!("could not read part {} of {count}: {error}", index + 1)
                })?;
                usage.input_tokens += used.input_tokens;
                usage.output_tokens += used.output_tokens;
                notes.push(note);
            }
            let text = stand_in(name, document.len(), first_parts, &notes);
            if !needs_parts(text.len(), self.other_tokens, self.window) {
                return Ok(Digest { text, parts: first_parts, rounds: round, usage });
            }
            if text.len() >= current.len() {
                return Err("the notes came out no shorter than what they were taken from".into());
            }
            current = notes.join("\n\n");
            current_name = format!("notes on {name}");
        }
        Err(format!("the notes were still too large after {MAX_ROUNDS} rounds"))
    }

    /// Streams one part's notes, sending it again after a passing failure that came before any
    /// reply.
    async fn read_part(
        &self,
        request: &ChatRequest,
        progress: &mut impl FnMut(Progress),
    ) -> Result<(String, Usage), String> {
        let mut attempt = 0;
        loop {
            let mut reply = String::new();
            let mut usage = Usage::default();
            let mut started = false;
            let mut truncated = false;
            let result = async {
                let mut stream = self.provider.stream(request).await?;
                while let Some(event) = stream.next().await {
                    match event? {
                        StreamEvent::PromptProgress(update) if !started => {
                            progress(Progress::Prompt(update));
                        }
                        StreamEvent::Text(text) => {
                            started = true;
                            reply.push_str(&text);
                            progress(Progress::Writing(text));
                        }
                        StreamEvent::Reasoning(text) => {
                            started = true;
                            progress(Progress::Thinking(text));
                        }
                        StreamEvent::Usage(used) => usage = used,
                        StreamEvent::Finished(reason) => truncated = reason == "length",
                        StreamEvent::PromptProgress(_) => {}
                    }
                }
                Ok::<(), crate::Error>(())
            }
            .await;
            match result {
                Err(error) if !started && error.is_transient() && attempt < PART_RETRIES => {
                    attempt += 1;
                    progress(Progress::Retrying { attempt, reason: error.to_string() });
                    tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
                }
                Err(error) => return Err(error.to_string()),
                Ok(()) => {
                    let note = crate::compact::summary_from_reply(&reply)
                        .ok_or("the model returned no notes")?;
                    // Notes cut off by the token limit are still worth more than nothing.
                    let note = if truncated { format!("{note}\n[notes cut off]") } else { note };
                    progress(Progress::Done { note_bytes: note.len(), usage });
                    return Ok((note, usage));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::BoxFuture;
    use futures_util::stream;
    use std::sync::Mutex;

    #[test]
    fn small_documents_fit_and_large_ones_do_not() {
        assert!(!needs_parts(4_000, 0, 8_000));
        assert!(needs_parts(40_000, 0, 8_000));
        // The rest of the request counts too.
        assert!(needs_parts(4_000, 7_000, 8_000));
        assert!(!needs_parts(100, 0, 0));
    }

    #[test]
    fn parts_end_at_line_breaks_and_cover_everything() {
        let text = "alpha\nbeta\ngamma\ndelta\n";
        let parts = split(text, 12);
        assert_eq!(parts, ["alpha\nbeta\n", "gamma\ndelta\n"]);
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn long_lines_are_cut_without_splitting_characters() {
        let text = "é".repeat(10);
        let parts = split(&text, 5);
        assert!(parts.iter().all(|part| part.len() <= 5));
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn an_early_line_break_does_not_leave_a_sliver() {
        let parts = split("a\nbbbbbbbbbbbbbbbbbbbb", 10);
        assert_eq!(parts[0], "a\nbbbbbbbb");
    }

    #[test]
    fn empty_text_is_one_empty_part() {
        assert_eq!(split("", 10), [""]);
    }

    #[test]
    fn the_part_request_names_the_part_and_carries_the_request() {
        let request = part_request("m", Options::default(), "big.log", "why did it crash?", (1, 3), 400, "body");
        let text = &request.messages[0].content;
        assert!(text.contains("part 2 of 3"), "{text}");
        assert!(text.contains("why did it crash?"));
        assert!(text.contains("about 400 words"));
        assert!(text.contains("<part number=\"2\">\nbody\n</part>"));
    }

    #[test]
    fn notes_share_the_room_left_in_the_window() {
        assert_eq!(note_words(100_000, 10_000, 4), 40_000 / 4 * 3 / 4);
        assert_eq!(note_words(1_000, 900, 4), MIN_NOTE_WORDS);
    }

    #[test]
    fn the_stand_in_explains_itself_and_numbers_the_notes() {
        let text = stand_in("big.log", 400_000, 2, &["one".into(), " two ".into()]);
        assert!(text.starts_with("[sparkle: big.log (~100k tokens) was too large"), "{text}");
        assert!(text.contains("read in 2 parts"));
        assert!(text.ends_with("<notes part=\"2\">\ntwo\n</notes>"));
    }

    struct Echo {
        requests: Mutex<Vec<ChatRequest>>,
        reply: String,
    }

    impl Provider for Echo {
        fn stream<'a>(&'a self, request: &'a ChatRequest) -> BoxFuture<'a, crate::Result<crate::EventStream>> {
            self.requests.lock().unwrap().push(request.clone());
            let events = vec![
                StreamEvent::Text(self.reply.clone()),
                StreamEvent::Usage(Usage { input_tokens: 10, output_tokens: 2 }),
            ];
            Box::pin(async move { Ok(Box::pin(stream::iter(events.into_iter().map(Ok))) as crate::EventStream) })
        }
    }

    #[tokio::test]
    async fn a_document_is_read_part_by_part_into_notes() {
        let provider = Echo { requests: Mutex::new(Vec::new()), reply: "short note".into() };
        let options = Options::default();
        let reading = Reading {
            provider: &provider,
            model: "m",
            options: &options,
            request: "summarize",
            window: 4_000,
            other_tokens: 100,
        };
        let document = "line of text\n".repeat(4_000);
        let mut seen = Vec::new();
        let digest = reading.run("big.txt", &document, |progress| seen.push(progress)).await.unwrap();
        let count = provider.requests.lock().unwrap().len();
        assert!(count > 1);
        assert_eq!(digest.parts, count);
        assert_eq!(digest.rounds, 1);
        assert_eq!(digest.usage, Usage { input_tokens: 10 * count as u64, output_tokens: 2 * count as u64 });
        assert_eq!(seen[0], Progress::Part { index: 0, count, round: 1 });
        assert_eq!(seen[1], Progress::Writing("short note".into()));
        let usage = Usage { input_tokens: 10, output_tokens: 2 };
        assert_eq!(seen[2], Progress::Done { note_bytes: 10, usage });
        assert!(digest.text.contains("short note"));
        assert!(digest.text.len() < document.len());
    }

    #[tokio::test]
    async fn notes_that_never_shrink_are_an_error_not_a_loop() {
        let provider = Echo { requests: Mutex::new(Vec::new()), reply: "x".repeat(20_000) };
        let options = Options::default();
        let reading = Reading {
            provider: &provider,
            model: "m",
            options: &options,
            request: "",
            window: 4_000,
            other_tokens: 0,
        };
        let document = "y".repeat(20_000);
        let error = reading.run("big.txt", &document, |_| {}).await.unwrap_err();
        assert!(error.contains("no shorter"), "{error}");
    }
}
