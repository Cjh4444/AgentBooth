# Roadmap

Done: chat, copy boxes, plan review, messages between agents, names and alerts, `:find`, session picker and full-text search, @files, pasted images with previews, prompt in an editor, usage, a cache timer and a custom status line, a context line for new sessions, `:handoff`, `:reload`, renamed from `acpx` to AgentBooth (`booth`), several agents in one window with a grid (`:new`, `:close`, ←), messages to an agent while it works, folded tool calls, subagents with their own transcripts.

Next (asked for 2026-12-22):

1. **Show Gemini's 5-hour and 7-day limits.** The user says Gemini reports them, but booth reads only Claude's form (`_meta["_claude/rateLimit"]`, in `Reported::take_update`, `src/status.rs`). The `agy` program (1.6.1) names quota messages such as `RetrieveUserQuotaSummary`; whether any of it comes over ACP isn't known. First record what `agy acp` sends in `usage_update`, prompt responses and `_meta`, with a probe like `examples/probe_subagents.rs` (commit `bc20ab5`) that the user runs, as the sandbox hides the sign-in. Never read `agy`'s credentials or show the account email.
2. **Open the grid while there's text in the prompt.** ← opens it only from an empty prompt, so a half-typed prompt locks the user out of the other agents. Suggested: a key that always works, and ← when the cursor is already at the start. The text must stay with its agent, and be there on coming back.

Still to check with real agents:

1. **How `agy` says a usage limit was reached.** Until that's known, `:handoff` from Gemini may send the limit message as the summary.
2. **Resuming a session whose subagents were running.**

Not planned: sharp image previews in iTerm, as the block previews are good enough for now. Making the user scroll to the end of a long approval before accepting it: booth shows it all, and reading it is up to them (decided 2026-12-22).
