# Roadmap

Done: chat, copy boxes, plan review, messages between agents, names and alerts, `:find`, session picker and full-text search, @files, pasted images with previews, prompt in an editor, usage (Claude and Gemini 5-hour and 7-day limits), a cache timer and a custom status line, a context line for new sessions, `:handoff`, `:reload`, renamed from `acpx` to AgentBooth (`booth`), several agents in one window with a grid (`:new`, `:close`, ←), messages to an agent while it works, folded tool calls, subagents with their own transcripts, the grid from any prompt (ctrl+t), arrow keys that stop at an edge when held, a menu of agents at startup, `booth --resume` over every agent's history, `:new <agent> <name>`, times on messages and actions, the mouse and selection in the message box, starting an agent by its model, switching a conversation to any agent's model (`:model`), a chatroom for messages between agents in every project (`:messages`), one message to several agents, a guided tour (`booth tour`), the subagents of `agy`.

Next: nothing is planned.

Still to check with real agents:

1. **How `agy` says a usage limit was reached.** Until that's known, `:handoff` from Gemini may send the limit message as the summary.
2. **Whether asking `agy acp` for its models leaves a session behind.** booth starts each agent in the background to read its list. Claude left none (2026-12-23).
3. **Messages between Gemini agents, and in groups of more than three.** Only three Claude agents have been tried (2026-12-23). A message to a group counts once towards the limit of 10, so a large group could use up usage limits quickly; a cap on its size would help.
4. **Approvals that `agy`'s subagents ask for.** The user tried the subagents live and they show (2026-12-25). Not known: under which session `agy` asks, and so whether the approval names the subagent.

Thinking about (the user hasn't decided, so don't build it yet):

1. **Talking to agents from the chatroom** (raised 2026-12-23). `:messages` is read only: the user watches agents talk but can't join in. The idea is a message box in an open room that sends to everyone in it. To settle first: whether what the user writes there reaches agents as the user's own words or as a message like any other, since agents treat other agents' messages as requests and not as permission; what the user is called in the room; and whether it can reach agents in other projects, as the view shows all of them.

Not planned: sharp image previews in iTerm, as the block previews are good enough for now. Making the user scroll to the end of a long approval before accepting it: booth shows it all, and reading it is up to them (decided 2026-12-22). `agy`'s Claude and GPT models, as their limits are small; if they are ever wanted, their names end in "(agy)".
