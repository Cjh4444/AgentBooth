# Roadmap

Done: chat, copy boxes, plan review, messages between agents, names and alerts, `:find`, session picker and full-text search, @files, pasted images with previews, prompt in an editor, usage, a cache timer and a custom status line, a context line for new sessions, `:handoff`, `:reload`, renamed from `acpx` to AgentBooth (`booth`), several agents in one window with a grid (`:new`, `:close`, ←), messages to an agent while it works, folded tool calls, subagents with their own transcripts.

Next: nothing planned.

Still to check with real agents:

1. **How `agy` says a usage limit was reached.** Until that's known, `:handoff` from Gemini may send the limit message as the summary.
2. **Two approvals in a row, answered with the mouse.** Clicks skip the short delay that keys have, so a double-click might also answer the second one.
3. **What esc does to Claude's subagents.** Known only from the adapter's code (0.118.1): stopping the agent ends the subagents it waits for, and background ones go on.
4. **Resuming a session whose subagents were running.**
5. **shift+→ in the grid in iTerm.**

Undecided: whether a long approval must be scrolled to its end before it can be accepted.

Not planned: sharp image previews in iTerm. The block previews are good enough for now.
