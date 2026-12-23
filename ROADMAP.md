# Roadmap

Done: chat, copy boxes, plan review, messages between agents, names and alerts, `:find`, session picker and full-text search, @files, pasted images with previews, prompt in an editor, usage, a cache timer and a custom status line, a context line for new sessions, `:handoff`, `:reload`, renamed from `acpx` to AgentBooth (`booth`), several agents in one window with a grid (`:new`, `:close`, ←), messages to an agent while it works, folded tool calls, subagents with their own transcripts.

Next: the status line (asked for 2026-12-22).

1. **Color the context use the way Claude Code's status line does.** Now `ctx` is one color for the whole number: cyan below 60%, yellow below 90%, then red (`level` in `src/status.rs`), so it looks all blue most of the time. Settle on Claude's colors and limits first.
2. **Show Gemini's 5-hour and 7-day limits.** booth reads only the form in which Claude's adapter reports them. Find out whether `agy acp` reports its limits at all, and in what form.

Still to check with real agents:

1. **How `agy` says a usage limit was reached.** Until that's known, `:handoff` from Gemini may send the limit message as the summary.
2. **Two approvals in a row, answered with the mouse.** Clicks skip the short delay that keys have, so a double-click might also answer the second one.
3. **What esc does to Claude's subagents.** Known only from the adapter's code (0.118.1): stopping the agent ends the subagents it waits for, and background ones go on. Once its turn is over, esc stops those one by one.
4. **Resuming a session whose subagents were running.**

Not planned: sharp image previews in iTerm, as the block previews are good enough for now. Making the user scroll to the end of a long approval before accepting it: booth shows it all, and reading it is up to them (decided 2026-12-22).
