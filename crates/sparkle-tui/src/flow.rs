//! Word wrapping for text streamed straight to a terminal, so replies printed outside the chat
//! keep the same readable column the chat gives them.

use unicode_width::UnicodeWidthChar;

use crate::view::MAX_CONTENT_WIDTH;

/// The column replies wrap at in a terminal `columns` wide: the chat's, a little in from the
/// right edge and no wider than reads comfortably.
pub fn reading_width(columns: u16) -> usize {
    usize::from(columns.saturating_sub(2).clamp(10, MAX_CONTENT_WIDTH))
}

/// The reading width for the terminal sparkle is running in, or `None` when there is no terminal
/// to measure.
pub fn terminal_reading_width() -> Option<usize> {
    crossterm::terminal::size().ok().map(|(columns, _)| reading_width(columns))
}

/// Wraps streamed text at word boundaries as it arrives. Lines inside fenced code blocks are left
/// alone, so code copied from the terminal has no breaks added to it. Wrapped list items and
/// quotes continue under their text rather than under their marker.
#[derive(Debug)]
pub struct Flow {
    width: usize,
    /// Cells used on the current output row.
    column: usize,
    /// The word being collected, not yet written.
    word: String,
    word_width: usize,
    /// Spaces seen since the last word, written only if the next word fits after them.
    spaces: usize,
    /// The current source line so far, for spotting code fences, list markers and quotes.
    line: String,
    in_fence: bool,
}

impl Flow {
    pub fn new(width: usize) -> Self {
        Self {
            width: width.max(10),
            column: 0,
            word: String::new(),
            word_width: 0,
            spaces: 0,
            line: String::new(),
            in_fence: false,
        }
    }

    /// Takes the next piece of the stream and returns what can be written so far. A word is held
    /// back until it ends, since only then is it known whether it fits.
    pub fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        for character in text.chars() {
            if character == '\n' {
                self.end_line(&mut out);
                continue;
            }
            // A fence, or a line that may still turn out to be one, is written as it comes.
            if self.in_fence || self.might_be_fence(character) {
                self.line.push(character);
                self.flush_word(&mut out);
                out.push(character);
                self.column += character.width().unwrap_or(0);
                continue;
            }
            self.line.push(character);
            if character == ' ' || character == '\t' {
                self.flush_word(&mut out);
                self.spaces += if character == '\t' { 4 } else { 1 };
            } else {
                self.word.push(character);
                self.word_width += character.width().unwrap_or(0);
            }
        }
        out
    }

    /// Writes whatever is still held back, at the end of the stream.
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        self.flush_word(&mut out);
        out
    }

    /// Whether the line so far, with `next` added, could be the start of a code fence.
    fn might_be_fence(&self, next: char) -> bool {
        let trimmed = self.line.trim_start();
        let leading = self.line.len() - trimmed.len();
        if leading > 3 || !(next == '`' || next == '~') {
            return false;
        }
        trimmed.chars().all(|character| character == next)
    }

    fn end_line(&mut self, out: &mut String) {
        self.flush_word(out);
        let trimmed = self.line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            self.in_fence = !self.in_fence;
        }
        out.push('\n');
        self.line.clear();
        self.column = 0;
        self.spaces = 0;
    }

    /// Writes the collected word, starting a new row first when it would not fit on this one.
    fn flush_word(&mut self, out: &mut String) {
        if self.word.is_empty() {
            // Leading indentation is kept as written.
            if self.column == 0 && self.spaces > 0 && !self.in_fence {
                out.push_str(&" ".repeat(self.spaces));
                self.column = self.spaces;
                self.spaces = 0;
            }
            return;
        }
        let needed = self.spaces + self.word_width;
        if self.column > 0 && self.column + needed > self.width {
            let hang = self.hanging_indent();
            out.push('\n');
            out.push_str(&" ".repeat(hang));
            self.column = hang;
        } else {
            out.push_str(&" ".repeat(self.spaces));
            self.column += self.spaces;
        }
        out.push_str(&self.word);
        self.column += self.word_width;
        self.word.clear();
        self.word_width = 0;
        self.spaces = 0;
    }

    /// Where a wrapped row of the current line starts: under the text of a list item or quote,
    /// or at the line's own indentation.
    fn hanging_indent(&self) -> usize {
        let trimmed = self.line.trim_start();
        let leading = self.line.len() - trimmed.len();
        let marker = if let Some(rest) = trimmed.strip_prefix("> ") {
            2 + rest.len() - rest.trim_start().len()
        } else if ["- ", "* ", "+ "].iter().any(|marker| trimmed.starts_with(marker)) {
            2
        } else {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            let after = &trimmed[digits..];
            if digits > 0 && (after.starts_with(". ") || after.starts_with(") ")) { digits + 2 } else { 0 }
        };
        (leading + marker).min(self.width / 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow_all(width: usize, pieces: &[&str]) -> String {
        let mut flow = Flow::new(width);
        let mut out: String = pieces.iter().map(|piece| flow.push(piece)).collect();
        out.push_str(&flow.finish());
        out
    }

    #[test]
    fn the_width_matches_the_chat() {
        assert_eq!(reading_width(80), 78);
        assert_eq!(reading_width(200), 110);
        assert_eq!(reading_width(5), 10);
    }

    #[test]
    fn words_wrap_before_the_width_and_short_lines_are_untouched() {
        let text = "the quick brown fox jumps over the lazy dog";
        assert_eq!(flow_all(15, &[text]), "the quick brown\nfox jumps over\nthe lazy dog");
        assert_eq!(flow_all(80, &["short\nlines\n"]), "short\nlines\n");
    }

    #[test]
    fn words_split_across_pieces_wrap_the_same() {
        let whole = flow_all(15, &["the quick brown fox jumps over the lazy dog"]);
        let pieces = flow_all(15, &["the qu", "ick bro", "wn fox ju", "mps over the la", "zy dog"]);
        assert_eq!(whole, pieces);
    }

    #[test]
    fn code_fences_are_never_wrapped() {
        let code = format!("```sh\n{}\n```\nafter the code", "echo ".repeat(10).trim_end());
        let out = flow_all(20, &[&code]);
        assert!(out.contains(&format!("\n{}\n", "echo ".repeat(10).trim_end())), "{out}");
        assert!(out.ends_with("```\nafter the code"));
        // Wrapping resumes after the fence closes.
        assert_eq!(flow_all(12, &["```\nx\n```\nwrap these words please"]), "```\nx\n```\nwrap these\nwords please");
    }

    #[test]
    fn list_items_and_quotes_continue_under_their_text() {
        assert_eq!(flow_all(14, &["- one two three four"]), "- one two\n  three four");
        assert_eq!(flow_all(14, &["12. one two three"]), "12. one two\n    three");
        assert_eq!(flow_all(14, &["> one two three"]), "> one two\n  three");
        assert_eq!(flow_all(16, &["    indented words here"]), "    indented\n    words here");
    }

    #[test]
    fn a_word_longer_than_the_line_is_written_whole() {
        let long = "x".repeat(30);
        assert_eq!(flow_all(10, &[&format!("a {long} b")]), format!("a\n{long}\nb"));
    }

    #[test]
    fn wide_characters_count_as_two_cells() {
        assert_eq!(flow_all(10, &["日本語 日本語"]), "日本語\n日本語");
    }
}
