# sparkle

A terminal-first chat and prompt tool for language models, written in Rust. It is a
reimagining of Simon Willison's [`llm`](https://llm.datasette.io/) CLI: the same pipe-friendly
command line, plus a full-screen chat interface.

sparkle is early. See [docs/PLAN.md](docs/PLAN.md) for the roadmap and what is implemented today.

## Try it

```sh
cargo run --release -p sparkle                       # open the chat interface
cargo run --release -p sparkle -- 'Capital of France?'
```

If you already use Python `llm`, sparkle reads its keys, aliases, default model and
`extra-openai-models.yaml`. It never writes to that directory.

## Command line

```sh
sparkle 'Capital of France?'             # stream a reply
sparkle --effort high 'Prove it'         # friendly flag for reasoning effort
sparkle --persona code 'Reverse a list'  # built-in system prompt
sparkle -S openai/gpt-3.5 'Hello'        # system prompt from the library, or a file path
sparkle --sf rules.md --sf tone.md 'Hi'  # build the system prompt from files
sparkle -f notes.md 'Summarize this'     # add a file to the prompt
sparkle chat -f notes.md                 # start a chat with a file attached
sparkle --prefill 'Sure:' 'Say hello'    # start the reply with your own words
git diff | sparkle 'Review this'         # pipe in context
sparkle -c 'Tell me more'                # continue the last conversation
sparkle -x 'Python hello world'          # print only the code block
sparkle --schema 'name, age int' 'A dog' # structured output
sparkle chat --plain                     # classic line-by-line chat
```

Replies go to stdout. Reasoning and animation go to stderr, so pipes receive only the reply.
In a terminal, replies and reasoning wrap at the same reading width as the chat (two columns in
from the edge, at most 110) and code blocks are left unwrapped; `--no-wrap` leaves wrapping to the
terminal. Output that is piped or redirected is never wrapped.

## Chat keys

| Key | Action |
| --- | --- |
| `enter` | Send, or queue the message while a reply is running |
| `shift+enter`, `ctrl+j` | New line |
| `esc` | Stop the reply |
| `tab` | Complete a `/command`, press again to cycle |
| `ctrl+t` | Show or hide thinking |
| `ctrl+o` | Show or hide compaction summaries |
| `shift+tab` | Cycle reasoning effort |
| `up`, `down` | Recall sent messages; `up` on an empty input takes back a queued one |
| mouse wheel, `pgup`, `pgdn`, `shift+up`, `shift+down` | Scroll the conversation |
| drag | Select text and copy it when the button comes up |
| double-click, triple-click | Copy a word, or a line |
| `shift` + drag | The terminal's own selection, in most terminals |
| `ctrl+c` | Stop the reply, or clear the input |
| `ctrl+c` or `ctrl+d` twice | Exit, when the input is empty |

Commands: `/help`, `/new`, `/model`, `/effort`, `/persona`, `/prompts`, `/system`, `/prefill`,
`/attach`, `/retry`, `/edit`, `/compact`, `/journal`, `/quit`.

`/model` alone opens a menu of the configured models, with type-to-filter and the active model
marked; enter switches to the highlighted model and esc closes it. `/model NAME` switches directly,
and tab completes model IDs and aliases after `/model `.

`/attach PATH` (or `/load PATH`) adds a file to your next message; tab completes the path. Text
files go in as a named block, and images, PDFs and audio as attachments. `/attach` alone lists what
is attached and `/attach clear` drops it.

When attached text, `-f` files or piped input would leave too little of the context window for a
reply, sparkle reads it in parts: the model writes notes on each part with your message in view,
and the notes are sent in place of the file. The chat asks first (enter to read it, esc to keep
editing); a one-shot `cat big.log | sparkle "why did it crash?"` does it straight away and reports
progress on stderr.

`/compact [summary|handoff|shake|trim] [FOCUS]` inserts an inline compaction divider to free
context while keeping earlier messages visible in the scrollback (press `ctrl+o` to expand or
collapse the summary). `summary` (default) and `handoff` ask the model to condense earlier turns;
`shake` elides large code blocks locally without a model call; `trim [N]` drops older turns locally
and keeps the latest `N` messages.

### The journal

In the chat, the model keeps a journal: short notes about you that she chooses to carry from one
conversation to the next. Writing is up to her and costs nothing extra. She writes a tag anywhere
in a reply, `<journal keep="3w">…</journal>`, which is saved and hidden from the transcript; a
faint `✎ noted` marks the reply. A note can be a line or a few sentences, and an optional
`about="topic"` files related notes under a heading, so a project's decisions stay together. She
decides how long each note stays on the current pages (`5d`, `3w`, `6m`, `1y` or `always`, 30 days
by default), and she takes one off early by quoting a few of its words,
`<journal forget="back soon"/>`. A quote acts only when it matches exactly one note, and the reply
is marked `✎ let go`. Nothing she writes is deleted: a note whose time is up, or that she lets go,
leaves the current pages but stays in the book, and writing it again brings it back.

She can keep more than one journal. They stand on a shelf, and up to two lie open on her desk, so
she can keep, say, work and personal apart; the guide suggests one is usually enough.
`<journal open="work"/>` takes a journal from the shelf (or starts a new one),
`<journal shelve="work"/>` puts it back, and `in="work"` on a note picks the journal when two are
open; otherwise notes go in the one opened first. The desk is shared by every chat and stays as she
leaves it. A third journal does not fit, and she is told so.

The current pages of the open journals reach her once, with the system prompt, when a conversation
opens, framed as background she need not mention or tend to; the shelf is listed by name only.
They are not refreshed mid-conversation, which keeps server prompt caches valid, and they are capped
at about 2,000 tokens for one open journal (about 1,500 each for two), newest first. A journal she
opens mid-conversation reaches her with your next message, as a `[sparkle: …]` note.

`/journal` shows the desk and shelf, `/journal <name>` reads one journal, `/journal clear [name]`
takes a journal's notes off the current pages (they stay in the book), and `/journal off` and
`/journal on` switch journals for the chat you are in (her notes leave or rejoin the system prompt
on the next message). They live in `journals/` in sparkle's data folder (`/journal path`), one
file per journal plus `desk.json`; a single `journal.jsonl` from before is moved there as
`journal`. `journal = false` in the config turns it off for good, and `sparkle chat --no-journal`
starts one chat without it. One-shot prompts and `--plain` chats never see it.

## System prompts

sparkle ships with a library of system prompts from the major model series, from GPT-3.5 and the
first Claude 3 and Gemini prompts through current releases. Open the browser with `/prompts`:

| Key | Action |
| --- | --- |
| type | Filter by name |
| `↑`, `↓`, `pgup`, `pgdn` | Move through the list |
| `←`, `→` | Switch vendor |
| `enter` | Use the highlighted prompt, and start new chats with it too |
| `ctrl+d` | Make it the default for new chats without using it now, or press again to remove it |
| `ctrl+o` | Choose an external file, with `tab` to complete paths |
| `esc` | Close |

Each row shows the prompt's estimated size and how much of the model's context window it would
fill alongside the current conversation. Prompts that reach the warning threshold are marked
`near`, and prompts that do not fit are marked `over`. The chat keeps showing a warning while the
next request is in that range, and one-shot prompts print it to stderr. Sizes are estimated at four
bytes per token. Context limits are known only for servers that report one, such as `llama-server`.

### Local prompt pack

`scripts/build-prompt-pack.py` imports every usable system prompt from a folder of prompt
collections (`~/Documents/prompt-libraries` by default) into sparkle's data folder. Model prompts
join their vendor's tab, and the rest appear under **Uncategorized**, where `tab` switches between
source collections. The pack is never committed because its sources carry many different licenses.

The build leaves out jailbreak, sexual, roleplay and harmful content, and holds back anything that
looks like personal data. `REPORT.tsv` in the pack lists every file and the reason for its outcome.

The same actions work without the browser:

```sh
sparkle prompts                          # list the library
sparkle prompts show openai/gpt-4o-2024-05
sparkle prompts default anthropic/claude-sonnet-4.5
sparkle prompts default ~/prompts/mine.md
sparkle prompts default off
```

In a chat, use `/prompts NAME`, `/prompts off`, `/prompts file PATH` and `/prompts default NAME`.
The prompt you choose in a chat, by any of these, `/persona` or `/system TEXT`, is remembered and
new chats start with it; turning it off forgets it. Text set with `/system` is kept in
`custom_prompt.md` in the config folder. Prompts given on the command line apply to that run only.
An explicit `--system`, `--system-prompt` or `--persona` takes priority over the default, and a
continued conversation keeps the system prompt it started with.

Switching the prompt partway through a conversation draws a `── System prompt: NAME` divider
where it happened, and the model is told at the same point that the replies above were written
under an earlier prompt. Many chat templates (llama.cpp's Qwen-style ones among them) reject a
system message after the first, so that note travels at the start of the next user message as a
`[sparkle: …]` line. The note is for this session only and is not saved to history.

Most library prompts were written for another product and describe its features, such as web
search, artifacts or memory of past chats, so a model will offer them. The chat therefore opens
the system prompt with a short note saying she is in sparkle, with today's date, that no tools or
other apps' features exist here, and how her journal works; when a library prompt is chosen, it
also closes with a one-line reminder. Tested on a local model, this stopped false claims about
memory and tools under the Claude, Gemini and GPT prompts, and stopped GPT-5.4's prompt from
producing fake tool calls. Prompts built around their own app's tools (the Gemini app, GPT-5.4
Thinking) can still pull a little. `sparkle_context = false` turns the note off; one-shot prompts
never get it.

The vendored prompts belong to their vendors and are not covered by sparkle's license. See
[crates/sparkle-core/prompts/README.md](crates/sparkle-core/prompts/README.md) for where each one
came from. `scripts/vendor-prompts.py` regenerates them from `scripts/prompt-manifest.tsv`.

## Configuration

`~/.config/sparkle/config.toml` is optional:

```toml
default_model = "bonsai2-mtp"
effort = "medium"
persona = "concise"
theme = "dusk"       # dusk or paper
icons = "auto"       # auto, nerd, unicode or ascii
animations = true
show_thinking = true # show reasoning as it arrives; ctrl+t in a chat overrides this
                     # and is remembered, while -R hides it for one run
smart_titles = true  # let the model name each new chat
context_warn_percent = 80 # warn when a request fills this much of the context window
retries = 5          # resend a failed request this many times, backing off 1s, 2s, 4s…
journal = true       # let the chat model keep a journal about you (see above)
sparkle_context = true # tell the chat model she is in sparkle (see System prompts)
mouse = true         # the wheel scrolls the conversation; false gives the terminal its mouse

[[models]]
id = "local"
api_base = "http://localhost:8080/v1"
aliases = ["l"]
```

Set `SPARKLE_REDUCED_MOTION=1` to turn animations off.

Copied text goes to `wl-copy`, `xclip`, `xsel` or `pbcopy`, whichever suits the session, and
otherwise to the terminal's own clipboard sequence (OSC 52), which is also what is used over SSH so
the text reaches your machine rather than the server. Set `SPARKLE_CLIPBOARD` to `osc52`,
`wl-copy`, `xclip`, `xsel`, `pbcopy` or `none` to choose.

## Packaging

Packages build offline from vendored crates. A commit tagged `v<version>` builds as that version;
any other commit builds as a snapshot such as `0.1.0^git20261119.bb3f91733`.

```sh
# Fedora and other RPM systems: SRPM and RPM in dist/rpmbuild/
sudo dnf install rpm-build rust cargo gcc gcc-c++ cmake
./scripts/build-rpm.sh                   # --without check skips the tests

# Debian and Ubuntu: source package and .deb in dist/debbuild/
sudo apt install build-essential devscripts debhelper cargo rustc cmake
./scripts/build-deb.sh                   # -d builds with a rustup toolchain if rustc < 1.89
```

Both run `scripts/make-sources.sh`, which writes the source tarball, the vendored crates, and the
license list of everything compiled into the binary to `dist/sources/`.
