//! Streaming output for the classic command line. Replies go to stdout, and reasoning and
//! animation go to stderr, so pipes only ever receive the reply.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures_util::StreamExt;
use sparkle_core::prefill::PrefillFilter;
use sparkle_core::{ChatRequest, PromptProgress, Provider, StreamEvent, Usage};
use sparkle_tui::anim;
use sparkle_tui::flow::{self, Flow};

const CLEAR_LINE: &str = "\r\x1b[2K";

#[derive(Clone, Copy, Debug)]
pub struct RenderOptions<'a> {
    pub hide_reasoning: bool,
    /// Text the reply was asked to continue from, already printed by the caller.
    pub prefill: Option<&'a str>,
    /// Collect the reply without printing it, for `--json` and `-x`.
    pub buffered: bool,
    /// Wrap text at the chat's reading width when it goes to a terminal.
    pub wrap: bool,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub text: String,
    pub reasoning: String,
    pub usage: Option<Usage>,
    pub duration_ms: u64,
}

/// Animated status on stderr, shown only when stderr is a terminal.
struct Spinner {
    enabled: bool,
    visible: bool,
    frame: u64,
    /// When the request was sent.
    started: Instant,
    /// Set while a local server is reading the prompt.
    progress: Option<PromptProgress>,
    /// Bytes of reasoning so far, counted whether or not it is shown.
    thinking_bytes: usize,
}

impl Spinner {
    fn new(enabled: bool, started: Instant) -> Self {
        Self { enabled, visible: false, frame: 0, started, progress: None, thinking_bytes: 0 }
    }

    /// The same reading the chat gives: what is happening, for how long, and how much thinking.
    fn label(&self) -> String {
        if let Some(progress) = self.progress {
            return progress.label();
        }
        let elapsed = seconds(self.started.elapsed());
        match self.thinking_bytes {
            0 => format!("Thinking  {elapsed}"),
            bytes => format!("Thinking  {elapsed} · ~{} tokens", thinking_tokens(bytes)),
        }
    }

    fn tick(&mut self) {
        if !self.enabled {
            return;
        }
        self.frame += 1;
        self.visible = true;
        eprint!("{CLEAR_LINE}{} {}", anim::spinner(self.frame), self.label());
        let _ = std::io::stderr().flush();
    }

    fn clear(&mut self) {
        if self.visible {
            eprint!("{CLEAR_LINE}");
            let _ = std::io::stderr().flush();
            self.visible = false;
        }
    }

    fn stop(&mut self) {
        self.clear();
        self.enabled = false;
    }
}

fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// Estimated tokens of reasoning, shortened the way the chat shortens counts.
fn thinking_tokens(bytes: usize) -> String {
    sparkle_core::context::compact_count(sparkle_core::context::estimate_tokens(bytes))
}

pub async fn stream_reply(
    provider: &dyn Provider,
    request: &ChatRequest,
    render: RenderOptions<'_>,
) -> Result<Outcome> {
    let mut filter = PrefillFilter::new(render.prefill.unwrap_or(""));
    let started = Instant::now();
    let stderr_is_terminal = std::io::stderr().is_terminal();
    let mut spinner = Spinner::new(stderr_is_terminal, started);
    let mut thinking_since: Option<Instant> = None;
    // In a terminal, text wraps at the chat's reading width; anything piped gets it unchanged.
    let wrap = |enabled: bool| enabled.then(flow::terminal_reading_width).flatten().map(Flow::new);
    let mut reply_flow = wrap(render.wrap && !render.buffered && std::io::stdout().is_terminal());
    let mut thinking_flow = wrap(render.wrap && stderr_is_terminal);
    let mut outcome = Outcome::default();
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    let mut stdout = std::io::stdout();
    let mut reasoning_open = false;

    let connect = provider.stream(request);
    tokio::pin!(connect);
    let mut stream = loop {
        tokio::select! {
            result = &mut connect => match result {
                Ok(stream) => break stream,
                Err(error) => {
                    spinner.stop();
                    return Err(error.into());
                }
            },
            _ = ticker.tick() => spinner.tick(),
        }
    };

    loop {
        let event = tokio::select! {
            event = stream.next() => event,
            _ = ticker.tick() => {
                spinner.tick();
                continue;
            }
        };
        let Some(event) = event else { break };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                spinner.stop();
                return Err(error.into());
            }
        };
        match event {
            StreamEvent::PromptProgress(progress) => {
                if outcome.reasoning.is_empty() && outcome.text.is_empty() {
                    spinner.progress = Some(progress);
                }
            }
            StreamEvent::Reasoning(text) => {
                // With reasoning hidden the spinner keeps running, now for the model's thinking.
                spinner.progress = None;
                spinner.thinking_bytes += text.len();
                thinking_since.get_or_insert_with(Instant::now);
                outcome.reasoning.push_str(&text);
                if !render.hide_reasoning {
                    spinner.stop();
                    reasoning_open = true;
                    if stderr_is_terminal {
                        let text = thinking_flow.as_mut().map_or_else(|| text.clone(), |flow| flow.push(&text));
                        eprint!("\x1b[2m{text}\x1b[0m");
                    } else {
                        eprint!("{text}");
                    }
                    let _ = std::io::stderr().flush();
                }
            }
            StreamEvent::Text(text) => {
                spinner.stop();
                if reasoning_open {
                    if let Some(rest) = thinking_flow.as_mut().map(Flow::finish) {
                        eprint!("\x1b[2m{rest}\x1b[0m");
                    }
                    if stderr_is_terminal {
                        let thought = thinking_since.map_or(Duration::ZERO, |since| since.elapsed());
                        let tokens = thinking_tokens(spinner.thinking_bytes);
                        eprintln!("\n\n\x1b[2mThought for {} · ~{tokens} tokens\x1b[0m\n", seconds(thought));
                    } else {
                        eprintln!("\n");
                    }
                    reasoning_open = false;
                }
                let text = filter.push(&text);
                outcome.text.push_str(&text);
                if !render.buffered {
                    let text = reply_flow.as_mut().map_or_else(|| text.clone(), |flow| flow.push(&text));
                    stdout.write_all(text.as_bytes())?;
                    stdout.flush()?;
                }
            }
            StreamEvent::Usage(usage) => outcome.usage = Some(usage),
            StreamEvent::Finished(_) => {}
        }
    }
    spinner.stop();
    if reasoning_open {
        if let Some(rest) = thinking_flow.as_mut().map(Flow::finish) {
            eprint!("\x1b[2m{rest}\x1b[0m");
        }
        eprintln!();
    }
    let held_back = filter.finish();
    outcome.text.push_str(&held_back);
    if !render.buffered {
        let held_back = match reply_flow.as_mut() {
            Some(flow) => format!("{}{}", flow.push(&held_back), flow.finish()),
            None => held_back,
        };
        stdout.write_all(held_back.as_bytes())?;
        stdout.flush()?;
    }
    outcome.duration_ms = started.elapsed().as_millis() as u64;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spinner_shows_prefill_progress_when_it_has_some() {
        let mut spinner = Spinner::new(false, Instant::now());
        assert!(spinner.label().starts_with("Thinking  0."), "{}", spinner.label());
        spinner.progress =
            Some(PromptProgress { processed: 83_000, total: 197_000, cache: 0, time_ms: 9 });
        assert_eq!(spinner.label(), "Prefilling 42% (83k/197k)");
    }

    #[test]
    fn the_spinner_counts_thinking_like_the_chat() {
        let mut spinner = Spinner::new(false, Instant::now() - Duration::from_millis(4_200));
        spinner.thinking_bytes = 1_400;
        assert_eq!(spinner.label(), "Thinking  4.2s · ~350 tokens");
        spinner.thinking_bytes = 8_000;
        assert!(spinner.label().ends_with("· ~2k tokens"), "{}", spinner.label());
    }
}
