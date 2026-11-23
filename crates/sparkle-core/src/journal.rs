//! The chat model's journals: short notes she chooses to keep about the person she talks with.
//!
//! She writes inline, anywhere in a reply, so keeping a note costs no extra request:
//!
//! ```text
//! <journal keep="3w">Learning Rust for a new job; likes worked examples.</journal>
//! <journal forget="new job"/>
//! <journal open="work"/>  <journal in="work">Ships on Fridays.</journal>  <journal shelve="work"/>
//! ```
//!
//! The tags stay in the conversation she sees, so she remembers having written them, but are
//! hidden from the transcript.
//!
//! Her journals stand on a shelf, and up to [`MAX_OPEN`] lie open on her desk. The desk is one
//! for every chat and stays as she leaves it. Only the open journals' current pages are shown to
//! her, once, with the system prompt, when a conversation opens. They are never refreshed
//! mid-conversation, which keeps local prompt caches valid and keeps the journals in the
//! background rather than in front of every turn. A journal she opens mid-conversation reaches
//! her with the next message instead, as a `[sparkle: …]` note.
//!
//! Nothing she writes is ever deleted. A note whose time runs out, or that she lets go, leaves
//! the current pages but stays in the book, and writing it again brings it back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const TAG: &str = "<journal";
const CLOSE: &str = "</journal>";
/// A note longer than this is cut, so that a single note cannot crowd out the rest. Room for
/// a few sentences, since a one-line limit made notes about real projects too cramped.
const MAX_NOTE_CHARS: usize = 800;
/// A topic is a short label; anything longer is cut.
const MAX_TOPIC_CHARS: usize = 40;
/// A journal's name is a short label too, and names its file.
const MAX_NAME_CHARS: usize = 40;
/// How long a note lasts when she does not say.
const DEFAULT_KEEP_SECS: u64 = 30 * DAY;
/// Room for one open journal's notes in the opening context, in bytes (about 2,000 tokens,
/// under 1% of a large context window).
const BLOCK_BUDGET: usize = 8000;
/// Room for each of two open journals: a little more in all, but less for each, so that a
/// second journal is a choice with a cost.
const SHARED_BUDGET: usize = 6000;
/// How many journals can be open at once.
pub const MAX_OPEN: usize = 2;
/// The journal she starts with, and where notes go when nothing is open.
pub const DEFAULT_BOOK: &str = "journal";

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// How a conversation opens when the journal is on. Kept short and deliberately unforceful:
/// writing is optional, the notes are background rather than an agenda, and one open journal
/// is the plain case.
const GUIDE: &str = "\
You keep a journal across your conversations with this person: a place for things you would \
want to remember about them, like what they care about, how they like to be helped, or threads \
worth returning to someday. Writing in it is entirely your choice, and most replies need \
nothing. To keep a note, put it anywhere in a reply:
<journal keep=\"3w\" about=\"topic\">a note, a line or a few sentences</journal>
about is optional and groups related notes under a topic, such as a project or a person; reuse \
a topic you already have when one fits. keep is how long the note stays on the current pages: \
days, weeks, months or years (5d, 3w, 6mo, 1y), or always. When its time is up a note leaves \
the current pages but stays in the journal, and writing the same note again brings it back. To \
take a note off the current pages early, quote a few of its words: \
<journal forget=\"words from the note\"/>.
Your journals stand on a shelf, and up to two can lie open on your desk; you see only the \
current pages of the open ones. One open journal suits nearly everything. A second is for \
keeping two parts of life apart, such as work and personal. To take a journal from the shelf, \
or start a new one: <journal open=\"name\"/>; to put one back: <journal shelve=\"name\"/>. With \
two open, a note goes in the first unless you add in=\"name\". Your desk stays as you leave it, \
from one conversation to the next. \
A tag only takes effect when it is written in your reply itself: planning one in your \
thinking, or saying you kept or let go of a note, does not do it. Journal tags are hidden from \
the conversation, though the person can open your journals if they choose to.";

const NOTES_INTRO: &str = "\
Your notes so far. They are background only: let them inform you quietly, with no need to \
mention them, act on them, or tend to them.";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub text: String,
    /// Unix seconds when the note was written or last renewed.
    pub written: u64,
    /// Unix seconds when the note leaves the current pages, or `None` to keep it there always.
    pub until: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The topic she filed the note under, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// Unix seconds when the note was taken off the current pages early, by her or by the
    /// person. It stays in the book all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub let_go: Option<u64>,
}

impl Entry {
    /// Whether the note is on the current pages.
    fn is_live(&self, at: u64) -> bool {
        self.let_go.is_none() && self.until.is_none_or(|until| until > at)
    }
}

/// Something she wrote in a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// A note to keep, for how many seconds (`None` for always), under which topic, and in which
    /// journal (`None` for the first one open).
    Keep { text: String, keep: Option<u64>, about: Option<String>, book: Option<String> },
    /// Takes off the current pages the one note whose text contains these words, in the named
    /// journal or else any open one. Words rather than numbers, because a note written earlier
    /// in the same conversation has no place in the list she was shown, and a guessed number
    /// would let go of the wrong note.
    Forget { words: String, book: Option<String> },
    /// Takes a journal from the shelf, starting it if there is none by that name.
    Open(String),
    /// Puts a journal back on the shelf.
    Shelve(String),
}

/// What carrying out a reply's actions changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub kept: usize,
    pub let_go: usize,
    pub opened: usize,
    pub shelved: usize,
}

impl Applied {
    pub fn any(self) -> bool {
        self.kept + self.let_go + self.opened + self.shelved > 0
    }

    fn add(&mut self, other: Applied) {
        self.kept += other.kept;
        self.let_go += other.let_go;
        self.opened += other.opened;
        self.shelved += other.shelved;
    }
}

/// A journal's name as she wrote it, tidied into something that can name a file: lowercase,
/// letters, digits, `-`, `_` and `'`, single spaces, and length capped. Empty means none.
pub fn book_name(value: &str) -> Option<String> {
    let kept: String = value
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '\'') { c } else { ' ' })
        .collect();
    let name = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim().to_string();
    (!name.is_empty()).then_some(name)
}

fn forget_action(value: &str, book: Option<String>) -> Option<Action> {
    let value = value.trim();
    // A bare number does nothing: notes are not numbered, so it can only be a guess.
    let usable = !value.is_empty() && !value.chars().all(|c| c.is_ascii_digit());
    usable.then(|| Action::Forget { words: value.to_string(), book })
}

/// A topic as she wrote it, tidied: spaces collapsed and length capped. Empty means none.
fn topic(value: &str) -> Option<String> {
    let topic = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let topic: String = topic.chars().take(MAX_TOPIC_CHARS).collect();
    (!topic.is_empty()).then_some(topic)
}

/// The words of a note, lowercased and without punctuation, so that a quote she shortens or
/// rewords a little ("back soon test journal") still finds its note.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Reads a duration such as `5d`, `3w`, `6m`, `1y`, `12h` or `always`.
pub fn parse_keep(value: &str) -> Option<Option<u64>> {
    let value = value.trim().to_ascii_lowercase();
    if matches!(value.as_str(), "always" | "forever" | "permanent") {
        return Some(None);
    }
    let split = value.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = value.split_at(split);
    let number: u64 = number.parse().ok().filter(|number| *number > 0)?;
    let unit = match unit.trim() {
        "h" | "hour" | "hours" => HOUR,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => 7 * DAY,
        "m" | "mo" | "month" | "months" => 30 * DAY,
        "y" | "year" | "years" => 365 * DAY,
        _ => return None,
    };
    Some(Some(number.saturating_mul(unit)))
}

/// Says roughly how long a span is, in the units she writes durations in.
fn span(seconds: u64) -> String {
    match seconds {
        s if s < DAY => format!("{}h", (s / HOUR).max(1)),
        s if s < 14 * DAY => format!("{}d", s / DAY),
        s if s < 60 * DAY => format!("{}w", s / (7 * DAY)),
        // "mo", not "m", which reads as minutes.
        s if s < 365 * DAY => format!("{}mo", s / (30 * DAY)),
        s => format!("{}y", s / (365 * DAY)),
    }
}

/// The value of `name="..."` (or single quotes) among a tag's attributes.
fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attributes;
    while let Some(index) = rest.find(name) {
        let after = rest[index + name.len()..].trim_start();
        let before_ok = index == 0 || !rest.as_bytes()[index - 1].is_ascii_alphanumeric();
        if before_ok && let Some(value) = after.strip_prefix('=') {
            let value = value.trim_start();
            let quote = value.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value = &value[1..];
                return value.find(quote).map(|end| &value[..end]);
            }
            let end = value.find(|c: char| c.is_whitespace() || c == '/' || c == '>');
            return Some(&value[..end.unwrap_or(value.len())]);
        }
        rest = &rest[index + name.len()..];
    }
    None
}

/// What a tag asks of the desk or the pages without a note in it: forgetting, opening or
/// shelving. `None` when it asks none of these, or asks with an empty name.
fn bare_action(attributes: &str) -> Option<Option<Action>> {
    let book = || attribute(attributes, "in").and_then(book_name);
    if let Some(value) = attribute(attributes, "forget") {
        return Some(forget_action(value, book()));
    }
    if let Some(value) = attribute(attributes, "open") {
        return Some(book_name(value).map(Action::Open));
    }
    // "close" is the word she may reach for.
    if let Some(value) = attribute(attributes, "shelve").or_else(|| attribute(attributes, "close")) {
        return Some(book_name(value).map(Action::Shelve));
    }
    None
}

/// A tag found in text: where it starts and ends, and what it asks for.
struct Found {
    start: usize,
    end: usize,
    action: Option<Action>,
}

/// Finds the next complete journal tag at or after `from`, or where an unfinished one starts.
fn next_tag(text: &str, from: usize) -> Option<Result<Found, usize>> {
    let start = from + text[from..].find(TAG)?;
    let after_name = start + TAG.len();
    // `<journalism>` is not a tag.
    if text[after_name..].chars().next().is_some_and(|c| !(c.is_whitespace() || c == '>' || c == '/'))
    {
        return next_tag(text, after_name);
    }
    let Some(open_end) = text[after_name..].find('>').map(|index| after_name + index) else {
        return Some(Err(start));
    };
    let attributes = &text[after_name..open_end];
    if attributes.trim_end().ends_with('/') {
        let action = bare_action(attributes).flatten();
        return Some(Ok(Found { start, end: open_end + 1, action }));
    }
    let Some(close) = text[open_end + 1..].find(CLOSE).map(|index| open_end + 1 + index) else {
        return Some(Err(start));
    };
    let body = text[open_end + 1..close].split_whitespace().collect::<Vec<_>>().join(" ");
    let body: String = body.chars().take(MAX_NOTE_CHARS).collect();
    let action = if let Some(action) = bare_action(attributes) {
        action
    } else if body.is_empty() {
        None
    } else {
        let keep = attribute(attributes, "keep").and_then(parse_keep).unwrap_or(Some(DEFAULT_KEEP_SECS));
        let about = attribute(attributes, "about").and_then(topic);
        let book = attribute(attributes, "in").and_then(book_name);
        Some(Action::Keep { text: body, keep, about, book })
    };
    Some(Ok(Found { start, end: close + CLOSE.len(), action }))
}

/// Everything she asked of her journals in a finished reply, in the order she wrote it.
pub fn actions(text: &str) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut from = 0;
    while let Some(Ok(found)) = next_tag(text, from) {
        actions.extend(found.action);
        from = found.end;
    }
    actions
}

/// The reply as the person sees it: tags removed, including one still arriving, and any line
/// left empty by a removed tag dropped.
pub fn strip(text: &str) -> String {
    if !text.contains('<') {
        return text.to_string();
    }
    let mut shown = String::with_capacity(text.len());
    let mut from = 0;
    let mut removed = false;
    loop {
        match next_tag(text, from) {
            Some(Ok(found)) => {
                shown.push_str(&text[from..found.start]);
                from = found.end;
                removed = true;
            }
            Some(Err(start)) => {
                shown.push_str(&text[from..start]);
                from = text.len();
                removed = true;
                break;
            }
            None => break,
        }
    }
    shown.push_str(&text[from..]);
    // While streaming, the start of a tag can arrive before the rest of its name.
    if let Some(index) = shown.rfind('<')
        && TAG.starts_with(&shown[index..])
    {
        shown.truncate(index);
    }
    if !removed {
        return shown;
    }
    let mut tidy = String::with_capacity(shown.len());
    let mut blank_run = 0;
    for line in shown.lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        tidy.push_str(line.trim_end());
        tidy.push('\n');
    }
    tidy.trim_matches('\n').to_string()
}

/// Writes `text` aside and moves it into place, so that a crash cannot leave half a file.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut staging = path.as_os_str().to_owned();
    staging.push(".tmp");
    std::fs::write(&staging, text)?;
    std::fs::rename(staging, path)
}

/// One journal on disk, one JSON note per line. Every note she ever kept is in it; only the
/// ones on the current pages are shown.
#[derive(Clone, Debug)]
pub struct Journal {
    path: PathBuf,
}

impl Journal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The notes on the current pages.
    pub fn entries(&self) -> Vec<Entry> {
        self.entries_at(now())
    }

    fn entries_at(&self, at: u64) -> Vec<Entry> {
        self.all().into_iter().filter(|entry| entry.is_live(at)).collect()
    }

    /// How many notes are in the book but off the current pages.
    pub fn resting(&self) -> usize {
        let at = now();
        self.all().iter().filter(|entry| !entry.is_live(at)).count()
    }

    /// Every note in the book; an unreadable line is skipped here but never lost, since a
    /// change is only saved over a file whose every line was read.
    fn all(&self) -> Vec<Entry> {
        self.read().map(|(entries, _)| entries).unwrap_or_default()
    }

    /// The notes, and the lines that could not be read, which are written back as they were.
    fn read(&self) -> Option<(Vec<Entry>, Vec<String>)> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let mut entries = Vec::new();
        let mut unread = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            match serde_json::from_str::<Entry>(line) {
                Ok(entry) => entries.push(entry),
                Err(_) => unread.push(line.to_string()),
            }
        }
        Some((entries, unread))
    }

    fn save(&self, entries: &[Entry], unread: &[String]) -> std::io::Result<()> {
        let mut text = String::new();
        for entry in entries {
            text.push_str(&serde_json::to_string(entry).map_err(std::io::Error::other)?);
            text.push('\n');
        }
        for line in unread {
            text.push_str(line);
            text.push('\n');
        }
        write_whole(&self.path, &text)
    }

    /// The indexes of the notes on the current pages that hold every word quoted.
    fn matching(entries: &[Entry], quoted: &str, at: u64) -> Vec<usize> {
        let wanted = words(quoted);
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_live(at))
            .filter(|(_, entry)| {
                let have = words(&entry.text);
                !wanted.is_empty() && wanted.iter().all(|word| have.contains(word))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// How many notes on the current pages a quote matches.
    fn count_matching(&self, quoted: &str, at: u64) -> usize {
        Self::matching(&self.all(), quoted, at).len()
    }

    /// Carries out the notes she wrote for this journal; opening and shelving are the shelf's.
    pub fn apply(&self, actions: &[Action], model: Option<&str>) -> std::io::Result<Applied> {
        self.apply_at(actions, model, now())
    }

    fn apply_at(&self, actions: &[Action], model: Option<&str>, at: u64) -> std::io::Result<Applied> {
        let mut applied = Applied::default();
        if actions.is_empty() {
            return Ok(applied);
        }
        let (mut entries, unread) = self.read().unwrap_or_default();
        let mut changed = 0;
        for action in actions {
            match action {
                Action::Keep { text, keep, about, .. } => {
                    let until = keep.map(|keep| at.saturating_add(keep));
                    // The same note written again is renewed rather than repeated, coming back
                    // to the current pages if it had left them, and can be filed under a topic
                    // it lacked.
                    let same = |entry: &&mut Entry| entry.text.eq_ignore_ascii_case(text);
                    if let Some(entry) = entries.iter_mut().find(same) {
                        entry.written = at;
                        entry.until = until;
                        entry.let_go = None;
                        if about.is_some() {
                            entry.about.clone_from(about);
                        }
                    } else {
                        let nanos = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |time| time.subsec_nanos());
                        entries.push(Entry {
                            id: format!("{at:x}-{nanos:x}-{changed}"),
                            text: text.clone(),
                            written: at,
                            until,
                            model: model.map(str::to_string),
                            about: about.clone(),
                            let_go: None,
                        });
                    }
                    changed += 1;
                    applied.kept += 1;
                }
                Action::Forget { words, .. } => {
                    // Vague words that match several notes let go of none.
                    if let [index] = Self::matching(&entries, words, at).as_slice() {
                        entries[*index].let_go = Some(at);
                        changed += 1;
                        applied.let_go += 1;
                    }
                }
                Action::Open(_) | Action::Shelve(_) => {}
            }
        }
        if changed > 0 {
            self.save(&entries, &unread)?;
        }
        Ok(applied)
    }

    /// Takes every note off the current pages, for the person who wants a fresh page. The notes
    /// stay in the book. Returns how many were taken off.
    pub fn clear_pages(&self) -> std::io::Result<usize> {
        let at = now();
        let Some((mut entries, unread)) = self.read() else { return Ok(0) };
        let mut cleared = 0;
        for entry in entries.iter_mut().filter(|entry| entry.is_live(at)) {
            entry.let_go = Some(at);
            cleared += 1;
        }
        if cleared > 0 {
            self.save(&entries, &unread)?;
        }
        Ok(cleared)
    }
}

/// Which journals lie open, first opened first, and when each was last taken out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Desk {
    open: Vec<String>,
    #[serde(default)]
    opened: BTreeMap<String, u64>,
}

impl Default for Desk {
    fn default() -> Self {
        Self { open: vec![DEFAULT_BOOK.to_string()], opened: BTreeMap::new() }
    }
}

/// Her journals: a folder of them, and the desk saying which lie open.
#[derive(Clone, Debug)]
pub struct Shelf {
    dir: PathBuf,
}

/// What a conversation is shown when it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Opening {
    pub text: String,
    /// Ids of the notes shown, oldest first within each journal.
    pub ids: Vec<String>,
    /// The journals open on the desk.
    pub books: Vec<String>,
}

/// What carrying out a reply did, and what she should be told of it with the next message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub applied: Applied,
    /// A `[sparkle: …]` note about a change to her desk, when there is one to tell.
    pub report: Option<String>,
}

fn quoted_list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Where her notes go, said plainly: what lies open and which takes a note by default.
fn desk_line(open: &[String]) -> String {
    match open {
        [] => format!("Your desk is empty; a note you write goes in \"{DEFAULT_BOOK}\"."),
        [one] => format!("Open on your desk: \"{one}\"."),
        [first, ..] => format!(
            "Open on your desk: {}. Notes go in \"{first}\" unless you add in=\"name\".",
            quoted_list(open)
        ),
    }
}

impl Shelf {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The shelf in `dir`, bringing over the single journal kept at `legacy` before there was a
    /// shelf, as the journal she starts with.
    pub fn open(dir: impl Into<PathBuf>, legacy: &Path) -> std::io::Result<Self> {
        let shelf = Self::new(dir);
        let first = shelf.book(DEFAULT_BOOK);
        if legacy.exists() && !first.path().exists() {
            std::fs::create_dir_all(&shelf.dir)?;
            std::fs::rename(legacy, first.path())?;
        }
        Ok(shelf)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The journal by this name, whether or not it has been written in yet.
    pub fn book(&self, name: &str) -> Journal {
        Journal::new(self.dir.join(format!("{name}.jsonl")))
    }

    fn desk_path(&self) -> PathBuf {
        self.dir.join("desk.json")
    }

    fn load_desk(&self) -> Desk {
        let Ok(text) = std::fs::read_to_string(self.desk_path()) else { return Desk::default() };
        let Ok(mut desk) = serde_json::from_str::<Desk>(&text) else { return Desk::default() };
        let mut open: Vec<String> = Vec::new();
        for name in desk.open.iter().filter_map(|name| book_name(name)) {
            if !open.contains(&name) && open.len() < MAX_OPEN {
                open.push(name);
            }
        }
        desk.open = open;
        desk
    }

    fn save_desk(&self, desk: &Desk) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(desk).map_err(std::io::Error::other)?;
        write_whole(&self.desk_path(), &text)
    }

    /// The journals open on the desk, first opened first.
    pub fn desk(&self) -> Vec<String> {
        self.load_desk().open
    }

    /// Every journal, open or on the shelf, by name.
    pub fn books(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|item| {
                let name = item.file_name().into_string().ok()?;
                name.strip_suffix(".jsonl").and_then(book_name)
            })
            .collect();
        names.extend(self.desk());
        names.sort();
        names.dedup();
        names
    }

    /// The journals on the shelf rather than the desk.
    pub fn shelved(&self) -> Vec<String> {
        let open = self.desk();
        self.books().into_iter().filter(|name| !open.contains(name)).collect()
    }

    /// Carries out what she wrote, in the order she wrote it.
    pub fn apply(&self, actions: &[Action], model: Option<&str>) -> std::io::Result<Outcome> {
        self.apply_at(actions, model, now())
    }

    fn apply_at(&self, actions: &[Action], model: Option<&str>, at: u64) -> std::io::Result<Outcome> {
        let mut outcome = Outcome::default();
        if actions.is_empty() {
            return Ok(outcome);
        }
        let mut desk = self.load_desk();
        let before = desk.clone();
        // Journals taken out in this reply, and whether each is new.
        let mut taken: Vec<(String, bool)> = Vec::new();
        let mut put_back: Vec<String> = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        let full = |desk: &Desk| {
            format!("your desk is full ({}): shelve one first", quoted_list(&desk.open))
        };
        for action in actions {
            match action {
                Action::Open(name) => {
                    if desk.open.contains(name) {
                        continue;
                    }
                    if desk.open.len() >= MAX_OPEN {
                        refused.push(format!("\"{name}\" stayed on the shelf, as {}.", full(&desk)));
                        continue;
                    }
                    taken.push((name.clone(), !self.book(name).path().exists()));
                    desk.open.push(name.clone());
                    desk.opened.insert(name.clone(), at);
                    put_back.retain(|shelved| shelved != name);
                    outcome.applied.opened += 1;
                }
                Action::Shelve(name) => {
                    let Some(index) = desk.open.iter().position(|open| open == name) else { continue };
                    desk.open.remove(index);
                    taken.retain(|(open, _)| open != name);
                    put_back.push(name.clone());
                    outcome.applied.shelved += 1;
                }
                Action::Keep { book, .. } => {
                    let target = book
                        .clone()
                        .or_else(|| desk.open.first().cloned())
                        .unwrap_or_else(|| DEFAULT_BOOK.to_string());
                    // Writing in a journal takes it from the shelf.
                    if !desk.open.contains(&target) {
                        if desk.open.len() >= MAX_OPEN {
                            refused.push(format!(
                                "A note for \"{target}\" was not kept, as {}.",
                                full(&desk)
                            ));
                            continue;
                        }
                        taken.push((target.clone(), !self.book(&target).path().exists()));
                        desk.open.push(target.clone());
                        desk.opened.insert(target.clone(), at);
                        put_back.retain(|shelved| shelved != &target);
                        outcome.applied.opened += 1;
                    }
                    let applied = self.book(&target).apply_at(std::slice::from_ref(action), model, at)?;
                    outcome.applied.add(applied);
                }
                Action::Forget { words, book } => {
                    let candidates = match book {
                        Some(book) => vec![book.clone()],
                        None => desk.open.clone(),
                    };
                    let counts: Vec<usize> =
                        candidates.iter().map(|name| self.book(name).count_matching(words, at)).collect();
                    // Vague words that match notes in several places let go of none.
                    if counts.iter().sum::<usize>() == 1 {
                        let index = counts.iter().position(|count| *count == 1).unwrap_or(0);
                        let applied =
                            self.book(&candidates[index]).apply_at(std::slice::from_ref(action), model, at)?;
                        outcome.applied.add(applied);
                    }
                }
            }
        }
        if desk != before {
            self.save_desk(&desk)?;
        }
        let budget = if desk.open.len() > 1 { SHARED_BUDGET } else { BLOCK_BUDGET };
        let mut lines: Vec<String> = Vec::new();
        for (name, new) in &taken {
            let (pages, _) = pages_from(self.book(name).entries_at(at), at, budget);
            lines.push(match (new, pages.is_empty()) {
                (true, _) => format!("You started a new journal, \"{name}\", and it is open on your desk."),
                (false, true) => format!("You took \"{name}\" from the shelf; its current pages are empty."),
                (false, false) => {
                    format!("You took \"{name}\" from the shelf. Its current pages:{pages}")
                }
            });
        }
        for name in &put_back {
            lines.push(format!("\"{name}\" is back on the shelf."));
        }
        lines.extend(refused);
        if desk.open != before.open {
            lines.push(desk_line(&desk.open));
        }
        if !lines.is_empty() {
            outcome.report = Some(format!("[sparkle: {}]", lines.join("\n")));
        }
        Ok(outcome)
    }

    /// The guide, the desk and shelf, and the open journals' current pages, as a conversation
    /// opens with them.
    pub fn opening(&self) -> Opening {
        self.opening_at(now())
    }

    fn opening_at(&self, at: u64) -> Opening {
        let desk = self.load_desk();
        let mut text = GUIDE.to_string();
        text.push_str("\n\n");
        text.push_str(&desk_line(&desk.open));
        let shelved: Vec<String> = self
            .books()
            .into_iter()
            .filter(|name| !desk.open.contains(name))
            .map(|name| {
                let count = self.book(&name).entries_at(at).len();
                let notes = if count == 1 { "1 note".to_string() } else { format!("{count} notes") };
                match desk.opened.get(&name) {
                    Some(when) => format!("\"{name}\" ({notes}, last open {} ago)", span(at.saturating_sub(*when))),
                    None => format!("\"{name}\" ({notes})"),
                }
            })
            .collect();
        if !shelved.is_empty() {
            text.push_str(&format!(" On your shelf: {}.", shelved.join(", ")));
        }
        let budget = if desk.open.len() > 1 { SHARED_BUDGET } else { BLOCK_BUDGET };
        let mut ids = Vec::new();
        let mut sections = Vec::new();
        for name in &desk.open {
            let (pages, shown) = pages_from(self.book(name).entries_at(at), at, budget);
            if !shown.is_empty() {
                sections.push(format!("Journal \"{name}\":{pages}"));
                ids.extend(shown);
            }
        }
        if !sections.is_empty() {
            text.push_str("\n\n");
            text.push_str(NOTES_INTRO);
            text.push('\n');
            text.push_str(&sections.join("\n"));
        }
        Opening { text, ids, books: desk.open }
    }
}

/// Lays out a journal's notes newest-last, keeping the newest that fit the budget, each on its
/// own line beginning with a newline. Returns the lines and the ids of the notes shown.
fn pages_from(mut entries: Vec<Entry>, at: u64, budget: usize) -> (String, Vec<String>) {
    entries.sort_by_key(|entry| entry.written);
    let mut kept: Vec<Entry> = Vec::new();
    let mut used = 0;
    for entry in entries.into_iter().rev() {
        let cost = entry.text.len() + 24;
        if used + cost > budget {
            break;
        }
        used += cost;
        kept.push(entry);
    }
    kept.reverse();
    let mut text = String::new();
    let line = |entry: &Entry| {
        let age = span(at.saturating_sub(entry.written));
        let left = entry.until.map_or("kept".to_string(), |until| {
            format!("{} left", span(until.saturating_sub(at)))
        });
        format!("\n- [{age} ago, {left}] {}", entry.text)
    };
    // Notes without a topic first, then each topic under its own heading, in the order each
    // topic first appears; topics differing only in case are one topic.
    for entry in kept.iter().filter(|entry| entry.about.is_none()) {
        text.push_str(&line(entry));
    }
    let mut topics: Vec<String> = Vec::new();
    for about in kept.iter().filter_map(|entry| entry.about.as_deref()) {
        if !topics.iter().any(|known| known.eq_ignore_ascii_case(about)) {
            topics.push(about.to_string());
        }
    }
    for heading in &topics {
        text.push_str(&format!("\n{heading}:"));
        let filed = |entry: &&Entry| entry.about.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(heading));
        for entry in kept.iter().filter(filed) {
            text.push_str(&format!("\n  {}", line(entry).trim_start_matches('\n')));
        }
    }
    (text, kept.into_iter().map(|entry| entry.id).collect())
}

/// One line per note for the person reading the journal.
pub fn describe(entry: &Entry) -> String {
    let at = now();
    let left = entry.until.map_or("always".to_string(), |until| {
        format!("{} left", span(until.saturating_sub(at)))
    });
    let about = entry.about.as_ref().map_or(String::new(), |about| format!("{about} · "));
    format!("{about}{} ago · {left} · {}", span(at.saturating_sub(entry.written)), entry.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sparkle-journal-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn temp_journal(name: &str) -> Journal {
        Journal::new(temp_dir(name).join("journal.jsonl"))
    }

    fn keep(text: &str, keep: Option<u64>) -> Action {
        Action::Keep { text: text.into(), keep, about: None, book: None }
    }

    fn keep_in(book: &str, text: &str) -> Action {
        Action::Keep { text: text.into(), keep: None, about: None, book: Some(book.into()) }
    }

    fn forget(words: &str) -> Action {
        Action::Forget { words: words.into(), book: None }
    }

    fn entry(id: &str, text: &str, written: u64, about: Option<&str>) -> Entry {
        Entry {
            id: id.into(),
            text: text.into(),
            written,
            until: None,
            model: None,
            about: about.map(str::to_string),
            let_go: None,
        }
    }

    fn texts(journal: &Journal, at: u64) -> Vec<String> {
        journal.entries_at(at).into_iter().map(|e| e.text).collect()
    }

    #[test]
    fn durations_read_the_way_she_writes_them() {
        assert_eq!(parse_keep("5d"), Some(Some(5 * DAY)));
        assert_eq!(parse_keep("3w"), Some(Some(21 * DAY)));
        assert_eq!(parse_keep("6m"), Some(Some(180 * DAY)));
        assert_eq!(parse_keep("6mo"), Some(Some(180 * DAY)));
        // Shown back as "mo", which cannot be mistaken for minutes.
        assert_eq!(span(364 * DAY), "12mo");
        assert_eq!(span(90 * DAY), "3mo");
        assert_eq!(parse_keep("1y"), Some(Some(365 * DAY)));
        assert_eq!(parse_keep("12 hours"), Some(Some(12 * HOUR)));
        assert_eq!(parse_keep("always"), Some(None));
        assert_eq!(parse_keep("soon"), None);
        assert_eq!(parse_keep("0d"), None);
    }

    #[test]
    fn notes_and_forgetting_are_read_from_a_reply() {
        let reply = "Sure!\n<journal keep=\"2w\">Prefers  short\n answers</journal>\nAlso \
                     <journal>No keep given</journal> and <journal forget=\"cats\"/> done. \
                     <journal keep='always'>Name is Sam</journal> <journalism> stays.";
        assert_eq!(
            actions(reply),
            vec![
                keep("Prefers short answers", Some(14 * DAY)),
                keep("No keep given", Some(DEFAULT_KEEP_SECS)),
                forget("cats"),
                keep("Name is Sam", None),
            ]
        );
    }

    #[test]
    fn journals_are_opened_shelved_and_written_in_by_name() {
        let reply = "<journal open=\"Work Stuff!\"/> <journal in=\"work stuff\">Ships Fridays</journal>\
                     <journal shelve='work stuff'/> <journal close=\"journal\"></journal>\
                     <journal open=\"  \"/> <journal forget=\"fridays\" in=\"work stuff\"/>";
        assert_eq!(
            actions(reply),
            vec![
                Action::Open("work stuff".into()),
                Action::Keep {
                    text: "Ships Fridays".into(),
                    keep: Some(DEFAULT_KEEP_SECS),
                    about: None,
                    book: Some("work stuff".into()),
                },
                Action::Shelve("work stuff".into()),
                Action::Shelve("journal".into()),
                Action::Forget { words: "fridays".into(), book: Some("work stuff".into()) },
            ]
        );
        assert_eq!(book_name("../etc/passwd").as_deref(), Some("etc passwd"));
        assert_eq!(strip("Okay.<journal open=\"work\"/> Done."), "Okay. Done.");
    }

    #[test]
    fn a_note_can_be_let_go_by_a_few_of_its_words() {
        // A bare number is only a guess, since notes are not numbered, so it does nothing.
        assert_eq!(
            actions("<journal forget=\"back soon\"/> <journal forget='2'></journal> <journal forget=\"\"/>"),
            vec![forget("back soon")]
        );
        let journal = temp_journal("forget-words");
        let at = 1_000_000;
        let notes = [
            keep("Name is Kelsey", None),
            keep("Kelsey said they'll be back soon to test the journal", None),
            keep("Kelsey likes tea", None),
        ];
        journal.apply_at(&notes, None, at).unwrap();
        // Words matching more than one note let go of none.
        let vague = journal.apply_at(&[forget("kelsey")], None, at).unwrap();
        assert_eq!(vague, Applied::default());
        // She often skips words when she quotes; every word she gives must be in the note.
        let missing = journal.apply_at(&[forget("back soon tomorrow")], None, at).unwrap();
        assert_eq!(missing, Applied::default());
        let applied = journal.apply_at(&[forget("BACK, soon.")], None, at).unwrap();
        assert_eq!(applied, Applied { let_go: 1, ..Applied::default() });
        assert_eq!(texts(&journal, at), ["Name is Kelsey", "Kelsey likes tea"]);
        // The note left the current pages but is still in the book.
        assert_eq!(journal.all().len(), 3);
        journal.apply_at(&[keep("Kelsey said they'll be back soon to test the journal", None)], None, at).unwrap();
        assert_eq!(journal.all().len(), 3, "writing it again brings the same note back");
        let reworded = journal.apply_at(&[forget("back soon test journal")], None, at).unwrap();
        assert_eq!(reworded.let_go, 1);
    }

    #[test]
    fn notes_can_be_filed_under_a_topic() {
        let reply = "<journal keep=\"3mo\" about=\"  sparkle   app \">Config lives in one file.</journal>\
                     <journal about=\"\">No topic.</journal>";
        assert_eq!(
            actions(reply),
            vec![
                Action::Keep {
                    text: "Config lives in one file.".into(),
                    keep: Some(90 * DAY),
                    about: Some("sparkle app".into()),
                    book: None,
                },
                keep("No topic.", Some(DEFAULT_KEEP_SECS)),
            ]
        );

        let at = 10_000_000;
        let entries = vec![
            entry("a", "Name is Kelsey", at - 5 * DAY, None),
            entry("b", "Config lives in one file", at - 4 * DAY, Some("sparkle")),
            entry("c", "Learning Rust", at - 3 * DAY, Some("Kelsey")),
            entry("d", "Prefers warnings over errors", at - 2 * DAY, Some("Sparkle")),
        ];
        let (text, _) = pages_from(entries, at, BLOCK_BUDGET);
        assert_eq!(
            text,
            "\n- [5d ago, kept] Name is Kelsey\
             \nsparkle:\n  - [4d ago, kept] Config lives in one file\
             \n  - [2d ago, kept] Prefers warnings over errors\
             \nKelsey:\n  - [3d ago, kept] Learning Rust"
        );
    }

    #[test]
    fn a_renewed_note_takes_the_topic_it_is_given() {
        let journal = temp_journal("renew-topic");
        let at = 1_000_000;
        journal.apply_at(&[keep("Likes tea", None)], None, at).unwrap();
        let filed = Action::Keep { text: "likes tea".into(), keep: None, about: Some("food".into()), book: None };
        journal.apply_at(&[filed], None, at + 1).unwrap();
        let entries = journal.entries_at(at + 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].about.as_deref(), Some("food"));
        assert!(describe(&entries[0]).starts_with("food · "));
    }

    #[test]
    fn the_person_sees_the_reply_without_tags() {
        let reply = "Hello there.\n\n<journal keep=\"1w\">Tired today</journal>\n\nHow can I help?";
        assert_eq!(strip(reply), "Hello there.\n\nHow can I help?");
        assert_eq!(strip("Inline <journal>x</journal>note."), "Inline note.");
        assert_eq!(strip("Plain <b>html</b> stays"), "Plain <b>html</b> stays");
        assert_eq!(strip("a < b and <journalism>"), "a < b and <journalism>");
    }

    #[test]
    fn a_tag_still_arriving_is_hidden_while_it_streams() {
        assert_eq!(strip("Okay. <jour"), "Okay. ");
        assert_eq!(strip("Okay. <journal keep=\"3d\">half a no"), "Okay.");
        assert_eq!(strip("Okay. <journal keep=\"3d\">done</journal> More"), "Okay.  More");
    }

    #[test]
    fn faded_notes_leave_the_pages_but_stay_in_the_book() {
        let journal = temp_journal("lifecycle");
        let start = 1_000_000;
        journal.apply_at(&[keep("Likes cats", Some(DAY)), keep("Name is Sam", None)], Some("m"), start).unwrap();
        assert_eq!(journal.entries_at(start).len(), 2);

        // Writing the same note again renews it instead of adding a copy.
        journal.apply_at(&[keep("likes cats", Some(7 * DAY))], None, start + 10).unwrap();
        assert_eq!(journal.entries_at(start + 2 * DAY).len(), 2);

        // After its time, a note is off the current pages; one kept always stays on them.
        let later = start + 30 * DAY;
        assert_eq!(texts(&journal, later), ["Name is Sam"]);
        // A later write does not lose the faded note, and writing it again brings it back.
        journal.apply_at(&[keep("Moved house", None)], None, later).unwrap();
        assert_eq!(journal.all().len(), 3);
        journal.apply_at(&[keep("Likes cats", Some(DAY))], None, later).unwrap();
        assert_eq!(texts(&journal, later), ["Likes cats", "Name is Sam", "Moved house"]);

        journal.apply_at(&[forget("name is sam"), forget("not a note")], None, later).unwrap();
        assert_eq!(texts(&journal, later), ["Likes cats", "Moved house"]);
        assert_eq!(journal.all().len(), 3);
    }

    #[test]
    fn clearing_the_pages_keeps_the_book_and_unreadable_lines() {
        let journal = temp_journal("clear");
        journal.apply(&[keep("Likes tea", None)], None).unwrap();
        let mut text = std::fs::read_to_string(journal.path()).unwrap();
        text.push_str("not json\n");
        std::fs::write(journal.path(), text).unwrap();
        assert_eq!(journal.clear_pages().unwrap(), 1);
        assert!(journal.entries().is_empty());
        assert_eq!(journal.resting(), 1);
        assert!(std::fs::read_to_string(journal.path()).unwrap().ends_with("not json\n"));
    }

    #[test]
    fn the_desk_holds_two_journals_and_notes_go_in_the_first() {
        let shelf = Shelf::new(temp_dir("desk"));
        let at = 1_000_000;
        assert_eq!(shelf.desk(), ["journal"]);
        let outcome = shelf.apply_at(&[keep("Name is Sam", None)], None, at).unwrap();
        assert_eq!(outcome.report, None, "nothing about the desk changed");

        let outcome = shelf.apply_at(&[Action::Open("work".into()), keep("Likes tea", None)], None, at).unwrap();
        assert_eq!(outcome.applied, Applied { kept: 1, opened: 1, ..Applied::default() });
        let report = outcome.report.unwrap();
        assert!(report.starts_with("[sparkle: You started a new journal, \"work\""), "{report}");
        assert!(report.ends_with("Notes go in \"journal\" unless you add in=\"name\".]"), "{report}");
        assert_eq!(texts(&shelf.book("journal"), at), ["Name is Sam", "Likes tea"]);

        shelf.apply_at(&[keep_in("work", "Ships on Fridays")], None, at).unwrap();
        // A third journal does not fit, and neither does a note for it.
        let outcome = shelf
            .apply_at(&[Action::Open("recipes".into()), keep_in("recipes", "Bread")], None, at)
            .unwrap();
        assert_eq!(outcome.applied, Applied::default());
        let report = outcome.report.unwrap();
        assert!(report.contains("\"recipes\" stayed on the shelf, as your desk is full"), "{report}");
        assert!(report.contains("A note for \"recipes\" was not kept"), "{report}");
        assert!(!shelf.book("recipes").path().exists());

        // Shelving the first makes the other the default, and the desk is saved for every chat.
        let outcome = shelf.apply_at(&[Action::Shelve("journal".into()), keep("Uses Rust", None)], None, at).unwrap();
        assert_eq!(outcome.applied.shelved, 1);
        assert_eq!(Shelf::new(shelf.dir()).desk(), ["work"]);
        assert_eq!(texts(&shelf.book("work"), at), ["Ships on Fridays", "Uses Rust"]);
        assert_eq!(shelf.shelved(), ["journal"]);

        // Taking one back from the shelf shows her its current pages.
        let outcome = shelf.apply_at(&[Action::Open("journal".into())], None, at + DAY).unwrap();
        let report = outcome.report.unwrap();
        assert!(report.contains("You took \"journal\" from the shelf. Its current pages:\n- [1d ago, kept] Name is Sam"), "{report}");
        assert_eq!(shelf.desk(), ["work", "journal"]);
    }

    #[test]
    fn a_quote_lets_go_only_when_it_matches_one_note_on_the_desk() {
        let shelf = Shelf::new(temp_dir("desk-forget"));
        let at = 1_000_000;
        shelf.apply_at(&[keep("Likes green tea", None), Action::Open("work".into()), keep_in("work", "Drinks tea at standup")], None, at).unwrap();
        let vague = shelf.apply_at(&[forget("tea")], None, at).unwrap();
        assert_eq!(vague.applied.let_go, 0);
        let named = shelf.apply_at(&[Action::Forget { words: "tea".into(), book: Some("work".into()) }], None, at).unwrap();
        assert_eq!(named.applied.let_go, 1);
        assert_eq!(texts(&shelf.book("journal"), at), ["Likes green tea"]);
    }

    #[test]
    fn the_opening_shows_the_desk_shelf_and_open_pages() {
        let shelf = Shelf::new(temp_dir("opening"));
        let at = 10_000_000;
        let opening = shelf.opening_at(at);
        assert!(opening.text.starts_with(GUIDE));
        assert!(opening.text.ends_with("Open on your desk: \"journal\"."), "{}", opening.text);
        assert!(!opening.text.contains(NOTES_INTRO));

        shelf.apply_at(&[keep("Name is Sam", None), Action::Open("recipes".into()), keep_in("recipes", "Bread")], None, at - 3 * DAY).unwrap();
        shelf.apply_at(&[Action::Shelve("recipes".into()), Action::Open("work".into())], None, at - DAY).unwrap();
        let opening = shelf.opening_at(at);
        assert!(
            opening.text.contains(
                "Open on your desk: \"journal\" and \"work\". Notes go in \"journal\" unless you add \
                 in=\"name\". On your shelf: \"recipes\" (1 note, last open 3d ago)."
            ),
            "{}",
            opening.text
        );
        assert!(opening.text.ends_with("Journal \"journal\":\n- [3d ago, kept] Name is Sam"), "{}", opening.text);
        assert!(!opening.text.contains("Bread"), "a shelved journal's pages are not shown");
        assert_eq!(opening.books, ["journal", "work"]);
        assert_eq!(opening.ids.len(), 1);
    }

    #[test]
    fn the_old_single_journal_becomes_the_first_on_the_shelf() {
        let dir = temp_dir("migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("journal.jsonl");
        Journal::new(&legacy).apply(&[keep("Name is Sam", None)], None).unwrap();
        let shelf = Shelf::open(dir.join("journals"), &legacy).unwrap();
        assert!(!legacy.exists());
        assert_eq!(texts(&shelf.book("journal"), now()), ["Name is Sam"]);
        assert_eq!(shelf.desk(), ["journal"]);
    }

    #[test]
    fn a_full_journal_keeps_the_newest_notes_within_budget() {
        let at = 10_000_000;
        let entries: Vec<Entry> = (0..100)
            .map(|index| entry(&index.to_string(), &"x".repeat(200), at - 1000 + index, None))
            .collect();
        let (text, ids) = pages_from(entries, at, BLOCK_BUDGET);
        assert!(text.len() < BLOCK_BUDGET + 100);
        assert_eq!(ids.last().map(String::as_str), Some("99"));
        assert!(ids.len() < 40);
    }
}
