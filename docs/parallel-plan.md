# Finish the roadmap in parallel

You are the hub. Split this work across subagents, keep your own context small, and finish with everything merged to `main`. The user approved this plan; don't re-plan it. They want to move fast and use their current quota window, so start the first wave right away.

## Steps

1. Read `AGENTS.md` and `ROADMAP.md`. Check that `git status` is clean, and note the commit at `main`. Don't read the source yourself.
2. Start tasks A to F **in one message, in the background**, each with the Agent tool, `isolation: "worktree"` and the model listed. Use the aliases `opus` and `sonnet`; the user wants Opus 5.6 and Sonnet 5.6.
3. Prompt each agent with: its task section, copied whole; the "Rules for every worker" section; and the base commit.
4. As workers finish, keep only their branch, commit, summary and risks. If one fails or is blocked, send it one follow-up. If that fails too, restart it once with a fresh `opus` agent, then leave it out and tell the user.
5. When all are done, start **one fresh `opus` agent in its own worktree** with the "Integration" section and the list of branches and summaries. Don't integrate yourself.
6. Start another fresh `opus` agent to review the integrated branch, read-only, with the "Review" section. Send confirmed findings back to the integrator to fix.
7. In the main checkout, run `git merge --ff-only <integration branch>`. Never force anything. If git or the sandbox refuses, give the user the exact command.
8. Update `ROADMAP.md`, log risks in the wiki's `security-notes` and update the wiki's `acpx` page, following `~/llm-wiki/AGENTS.md`. Then ask the user to run `just smoke` and `just install`, in that order, and give them a short list of what to try.

If you can't create worktrees through the Agent tool, stop and tell the user. The sandbox blocks `git worktree add`.

## Rules for every worker

- Check that your worktree is on the base commit you were given. Work only there, and commit to its branch.
- `AGENTS.md` is binding. Read the code you touch, its callers and its tests first.
- Several agents are changing this code at once, and `src/app.rs` is where they'll collide. Put new code in your own module, with its tests, and keep changes to `app.rs`, `main.rs`, `config.rs` and `app_tests.rs` small and local. Don't reformat, rename or tidy anything else.
- Don't edit `AGENTS.md`, `ROADMAP.md`, `docs/`, or the wiki. Don't run `just install`.
- The sandbox has no terminals or sockets, so `just smoke` can't run. Test the UI with `Rig` and the agent connection with `Live`, both in `src/app_tests.rs`. If you add something worth a smoke check, extend `tests/smoke.sh` and check it with `sh -n`.
- The sandbox blocks `~/.local/share/acpx` and `~/.config/acpx` on purpose. Tests use temporary folders and never real user data. Never put real conversations in the repo or in your report.
- Agent output, transcripts and file names are untrusted. Clean text with `text::clean` or `text::one_line`. Run programs with argument lists, never through a shell, unless the user wrote the command in their own config. Leave a hostile-input test for each risky check.
- No slow work on the UI thread: use a thread or `tokio` task and send the result back as an event.
- Add a dependency only if a few lines can't do the job.
- Before you finish, `just check`, `just test` and `just clippy` must pass. Commit with a message that says what the user gets.
- Report in under 200 words: branch and commit, what works, which shared files you changed and where, security risks, and what you didn't check.

## Tasks

### A. `:find` and a README (`sonnet`)
Build `docs/find.md` exactly as written, tests included. Then write a short `README.md`: what acpx is, install (`just install`), starting Claude and Gemini, naming and messaging agents, plan review, a table of keys and `:` commands taken from `HELP` in `src/app.rs`, and an example config. Describe only what exists on your branch.

### B. Search index (`opus`)
`src/history.rs`: a full-text index over old conversations, with no UI beyond a plain `acpx search <words>` that prints results.
- **Storage:** its own file, `~/.local/share/acpx/search.db`, created with the same private permissions as the message store (see `open` in `src/bus.rs`). Don't change `acpx.db`: open windows refuse a store with a newer version. It can be deleted and rebuilt at any time.
- **Claude:** `~/.claude/projects/<folder>/<session id>.jsonl`. Skip subagent transcripts in nested folders.
- **agy:** `~/.gemini/antigravity-cli/brain/<session id>/.system_generated/logs/transcript.jsonl`. Lines have `type` (`USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC` and others), `source`, `content`, `tool_calls` and `created_at`. Titles and folders are in `~/.gemini/antigravity-cli/conversation_summaries.db` (`title`, `workspace_uris`), opened read-only.
- **Agent messages:** read `acpx.db` read-only.
- **Index:** prompts, replies and tool-call titles, not raw tool output. Look at real files only to learn their structure.
- **Updating:** in the background, reading only what's new in files that changed. Tolerate half-written last lines, unknown line types and replaced files. Two windows may update at once.
- **Quoting:** what the user types is plain words, never FTS query syntax.
- **Load:** a few hundred conversations, a few hundred MB on disk. Queries take under 100 ms; test with generated data of that size.
- **Interface,** which task C builds against:

```rust
pub struct Session { pub agent: String, pub id: String, pub title: String, pub folder: PathBuf, pub updated: i64 } // unix ms
pub struct Hit { pub session: Session, pub snippet: String, pub matches: Vec<Range<usize>> } // byte ranges in snippet
#[derive(Default)]
pub struct Filter { pub agent: Option<String>, pub folder: Option<PathBuf>, pub since: Option<i64> }
pub struct History { /* .. */ }
impl History {
    pub fn open(path: &Path, home: &Path) -> Result<Self>;
    pub fn refresh(&mut self) -> Result<()>;                          // slow; call off the UI thread
    pub fn sessions(&self, filter: &Filter) -> Result<Vec<Session>>;  // newest first
    pub fn search(&self, words: &str, filter: &Filter) -> Result<Vec<Hit>>; // best first, one per session
}
```

`agent` is the acpx agent name (`claude`, `gemini`). All text returned is already cleaned.

### C. Session picker and search screen (`opus`)
`src/picker.rs`: one full-window screen to find and resume any session, built against B's interface. Until integration, add a minimal `src/history.rs` with those types and made-up data, and say so in your report; the integrator drops it for B's.
- Opens with `acpx --resume` without an id, and with `:resume` or `:search [words]` in a session.
- An empty box lists recent sessions. Typing searches as you go, with matches highlighted. Each result shows agent, title, folder and age.
- Tab switches between all agents and one. Another key switches between all folders and this project. Arrows, enter, esc, the wheel and clicks all work.
- Enter resumes the session in its own folder with its own agent. From inside a session, close the current agent cleanly first, exactly as quitting does, then start the other. Refuse with a clear message if its folder is gone or it's open in another window (`Bus::join` detects this).
- Session ids come from file names. Accept only the characters `resume_command` allows.

### D. Files, images and editor in the prompt (`opus`)
- **@files:** typing `@` opens a fuzzy picker over the project's files, respecting `.gitignore` and capped for large repos. Reuse the completion popup. Send each as an ACP resource link, leaving the text readable. Only existing files in the project count, checked after resolving symlinks.
- **Images:** pasting with ctrl+v while the clipboard holds an image attaches it, shown as a removable `[image 1]`. Limit the size, and check that the agent supports images before sending. Pasting text must work as it does now.
- **Editor:** ctrl+g opens the prompt in the user's editor, reusing `edit` in `src/main.rs`.
- `ToAgent::Prompt` becomes a list of content blocks. Queued prompts, returning them on stop, and set-aside drafts must keep their attachments.

### E. Usage and a custom status line (`sonnet`)
`src/status.rs`:
- Show context used, and tokens and plan quota where the agent reports them (`usage_update`, the prompt response's `usage` and `_meta`). Show nothing when it's not reported. Never show an account email.
- Let the user order segments in `config.toml`: `status = ["agent", "model", "mode", "context", "usage", "folder", "unread"]`, plus `{ command = ["program", "arg"], every = 10 }`. Commands run off the UI thread with a timeout; their output is cleaned and cut to one short line. With no config, the line looks as it does today, plus usage.
- The state on the right stays as it is.

### F. Wiki pointer and handoff (`sonnet`)
- **Wiki pointer:** an optional `context = "..."` in `config.toml`, sent as a separate content block with the first prompt of a new session, never a resumed one, and shown as a dim notice. Task D changes the prompt type, so keep this easy to merge.
- **`:handoff <name>`:** asks the current agent for a self-contained summary, then sends it to the named agent as a `task` message. If the agent can't answer, for example at a usage limit, send the user's recent prompts, the changed file names from git and the session id instead. If no agent has that name, say how to open one. Show the user what was sent.
- The message is sent as this window's own session, through `Bus::send`. Respect the 16 KB limit by cutting, and say so.

## Integration

You're merging finished branches into one. Start a branch from the base commit in your worktree and merge in this order: E, A, F, D, B, C. After each merge, resolve conflicts by keeping both behaviours and run `just test`. Read both sides before resolving; never drop a test to make things pass. Then:
- Replace C's stand-in `src/history.rs` with B's, and test the picker against the real index with sample data.
- Make F's context block use D's prompt type.
- Check that keys, `:` commands, completions and `HELP` don't clash, and that `README.md` covers everything now in the app.
- Check the cases that cross features: `:find` while a question arrives, a queued prompt with an image, switching sessions with a draft, and handoff while the agent is working.
- `just check`, `just test` and `just clippy` must pass at the end.

Report the branch and commit, conflicts and how you resolved them, anything left out, and all security risks from the workers.

## Review

Read-only. Review the integrated diff against the base commit for real bugs and security problems, not style. Look hardest at: untrusted text reaching the terminal or a command, paths escaping the project, session ids from file names, anything that could approve something without the user, lost prompts or drafts, work that blocks the UI, and tests that would pass with the check removed. Report at most 10 findings, each with file, line and a concrete way it fails.
