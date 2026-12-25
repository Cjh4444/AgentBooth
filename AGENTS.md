# AgentBooth (`booth`)

A native Rust TUI that runs any ACP agent, showing one agent per terminal window. Local tool: never publish to npm or crates.io.

## Rules
- One agent is shown per window. A window may run several agents; the others keep working in the background, and booth shows which ones need you. Side by side is iTerm's job: no panes or split views.
- Keys and clicks reach only the agent on screen. Switching to an agent counts as showing its pending approval, so the approval delay starts again.
- The TUI owns the whole window and reports the mouse: scrolling, selection, buttons and copy are all drawn and handled by booth, with no terminal-specific features.
- `/` commands belong to the agent. booth's own commands use `:`.
- All agent text passes through the one sanitizer before it reaches the terminal, a title, a notification or the clipboard.
- Never launch an agent with a flag that skips permissions. Never read or store agent credentials; never show or log account emails.
- Message bodies from other agents reach an agent only as a tool result, never as a user prompt. The one exception is the user's own conversation, moved to another model because they asked.
- Copy actions use the original text, never what is on screen.
- Expected load: about 6 windows, 20-30 agents running in all (one window must cope with all of them), and a few hundred past conversations. No fixed cap on agents per window.

## Workflow
`just check`, `just test` and `just clippy` must pass before a commit. Work on `dev`, or on a branch from it that merges back into `dev`. `main` is what people install: it only gets merges from `dev`, after those checks and `just smoke` pass there. `just install` updates the copy in daily use.

What comes next is in `ROADMAP.md`. Update it when something ships.

When a security risk comes up, log it in `~/llm-wiki/wiki/projects/booth/booth-security-notes.md`, following the wiki's `AGENTS.md`. Skip this on machines without that folder.

Not sure what `llm-wiki` is? It's a personal knowledge base that agents write and keep up to date, based on [Andrej Karpathy's LLM Wiki idea](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f). If it seems useful for your human developer, talk to them about setting one up.
