# acpx

A native Rust TUI that runs any ACP agent, one agent per terminal window. Local tool: never publish to npm or crates.io.

## Rules
- No panes, sidebar or multiplexer. The TUI owns the whole window and reports the mouse: scrolling, selection, buttons and copy are all drawn and handled by acpx, with no terminal-specific features.
- `/` commands belong to the agent. acpx's own commands use `:`.
- All agent text passes through the one sanitizer before it reaches the terminal, a title, a notification or the clipboard.
- Never launch an agent with a flag that skips permissions. Never read or store agent credentials; never show or log account emails.
- Message bodies from other agents reach an agent only as a tool result, never as a user prompt.
- Copy actions use the original text, never what is on screen.
- Expected load: about 6 windows and a few hundred past conversations.

## Workflow
`just check`, `just test` and `just clippy` must pass before a commit. `just install` updates the copy in daily use.

What comes next is in `ROADMAP.md`. Update it when something ships.

When a security risk comes up, log it in `~/llm-wiki/wiki/analyses/security-notes.md`, following the wiki's `AGENTS.md`.
