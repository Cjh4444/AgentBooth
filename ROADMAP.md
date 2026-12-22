# Roadmap

Done: chat, copy boxes, plan review, messages between agents, names and alerts, `:find`, session picker and full-text search, @files, pasted images with previews, prompt in an editor, usage, a cache timer and a custom status line, a context line for new sessions, `:handoff`, `:reload`, renamed from `acpx` to AgentBooth (`booth`).

Next: several agents in one window (decided 2026-12-21). `:new [agent]` starts another agent and shows it while the others keep working; `:close` stops the one on screen. Left arrow on an empty prompt opens a two-column grid of agents, moved through with the arrow keys or the mouse. The status line says when a hidden agent needs you. `:quit` and `:reload` cover every agent in the window. Subagents get their own transcripts and a nested grid. Plan: `docs/agents-plan.md`.

Still to check with real agents:

1. **How `agy` says a usage limit was reached.** Until that's known, `:handoff` from Gemini may send the limit message as the summary.
2. **Two approvals in a row, answered with the mouse.** Clicks skip the short delay that keys have, so a double-click might also answer the second one.

Not planned: sharp image previews in iTerm. The block previews are good enough for now.
