# Guide to booth

Everything booth does, in detail. For a first look, run `booth tour`. Inside booth, `:help` lists the keys and commands.

- [Start an agent](#start-an-agent)
- [Several agents in one window](#several-agents-in-one-window)
- [Review a plan](#review-a-plan)
- [Name and message agents](#name-and-message-agents)
- [Change the model](#change-the-model)
- [Find an earlier session](#find-an-earlier-session)
- [Files, images and the editor](#files-images-and-the-editor)
- [Times](#times)
- [Keys and commands](#keys-and-commands)
- [Config](#config)

## Start an agent

booth has two agents built in. Each needs its own program on your `PATH`, already signed in. For Claude, that is `npm install -g @agentclientprotocol/claude-agent-acp`; for Gemini, Google's Antigravity CLI. Other agents that speak ACP go in the [config](#config).

| Command | Agent | Program it runs |
|---|---|---|
| `booth claude` | Claude | `claude-agent-acp` |
| `booth gemini` | Gemini | `agy acp` |

`booth` on its own always starts a new session. It opens a menu of these and the agents in your config, with the one you last started a new session with selected, so enter is enough. An agent whose program is missing is listed with the reason and can't be started. esc or ctrl+c quits without starting anything.

Both start in `auto` mode if the agent offers it. When you quit, booth prints the command that picks the session up again (`cd -- <folder> && booth claude --resume <session>`).

## Several agents in one window

`:new gemini` starts another agent in this window and shows it; `:new` alone starts another of the same kind. `:new gemini reviewer` also names it `reviewer`, under the same rules as `:name`; if the name is taken or not allowed, nothing starts. The others keep working, and the status line says when one of them needs you. `:close` stops the one on screen. Closing the last one quits booth.

ctrl+t opens a grid of the agents in this window, and so does ← with the cursor at the start of the prompt. Holding an arrow key only moves: at the edge, let go and press it again to open or leave the grid, or to bring back an earlier prompt. In a terminal that doesn't report when a key is let go, pause half a second before pressing ← again, and holding ↑ or ↓ doesn't stop at the edge. Each agent keeps its own unsent prompt.

| Key | In the grid |
|---|---|
| arrows, wheel | move |
| enter, or click | show the agent |
| tab | open its subagents, if it has any |
| delete, then enter | stop the agent; the card says what would be lost |
| esc, or ← in the left column | go back |

Subagents have their own conversations. The main one shows a single line for them, which you can click to open them in the grid. You can answer a subagent's approvals and stop it with esc, but not send it prompts. Stopping the main agent can stop its subagents too, so booth asks for a second esc. If its turn is over and only subagents are still working, esc stops those, also after a second press. This needs an agent that reports its subagents, as Claude does. Gemini's `agy` doesn't, so booth reads them from the files `agy` keeps of its conversations; they can't be stopped one by one.

After switching agents, enter, esc and ctrl+c are ignored for half a second, so a key meant for one agent can't act on another.

## Review a plan

A plan opens for review by itself. `:review` opens the agent's last message the same way, and `:review <file>` opens a file.

| Key | On the review screen |
|---|---|
| up, down, `j`, `k`, click | move to a line |
| `v`, or drag | select lines |
| `c` | comment on the line or selection |
| `d` | delete the comment |
| `e` | edit the text in `$VISUAL` or `$EDITOR` (otherwise Zed, then vi) |
| `s` | send all comments and edits as one message |
| `a` | approve a plan (some cases ask you to press it twice) |
| esc or `q` | close, keeping your comments |

While the agent waits on a plan, `r` at the approval box reopens it.

## Name and message agents

Each agent gets a name: `claude`, `gemini`, then `claude-2` and so on. Choose one with `booth claude --name reviewer`, or rename it later with `:name reviewer`. A name is 1 to 64 lowercase letters, digits or dashes.

Agents open in the same project (the same git repository, or the same folder outside one) can message each other. Ask in plain words, for example "ask reviewer to check this diff". An idle agent is woken when mail arrives, and told it may reply without asking you. booth approves its own messaging tools without asking you, except for a subagent, whose messages go out under its agent's name. Everything else the receiving agent wants to do still follows its own approvals.

`:messages` shows what the agents said to each other in every project, one box for each group of agents, newest first. Type to search, or start with `:messages <words>`. Enter or a click opens a box as a chat, where new messages appear as they arrive, and esc goes back. Agents can send one message to several others, and answer everyone who got it; it shows once, in one chat. So do copies of the same text sent within a minute of each other. You can only read here, and looking marks nothing as read. A thread pauses after 10 messages until you type `:continue`; a message to a group counts once. Messages are kept in `~/.local/share/booth/booth.db`.

`:handoff <name>` asks this agent for a summary of the work and sends it to another agent in the project. If the agent can't write one, for example at a usage limit, booth sends your last five prompts and the names of the changed files instead. Either way you see exactly what was sent. The other agent may belong to another company.

## Change the model

`:model` lists the models of every installed agent, and `:model <model>` switches to one. A model of another agent starts that agent in place of this one, under the same name, and the whole conversation goes to it with your next prompt. Until it's ready, the agent you have carries on, and if anything goes wrong it stays. The new agent never starts in a looser permission mode than the old one had: unless booth knows a mode that allows no more, it starts in `default` (or the agent's `ask_mode` in [config](#config)), which asks. From `auto` that means pressing shift+tab if you want `auto` back. A conversation of more than about 300 KB is refused; use `:handoff` for those. Earlier sessions then list the conversation once, under the new model.

## Find an earlier session

`booth --resume` lists earlier sessions of every agent to choose from, and opens the chosen one with the agent it belongs to. To open one you know, name its agent first, as in `booth gemini --resume <session>`: without an agent, booth takes the session to be Claude's, and in `booth --resume gemini`, `gemini` is read as a session. Inside booth, `:resume` opens the same list and `:search <words>` searches it. The chosen session replaces the one in the window. If that would drop running work, queued prompts, an unsent review or an unsent prompt, booth asks you to press enter again.

| Key | In the list |
|---|---|
| typing | search what was said |
| up, down, page up, page down, wheel | move |
| enter, or click twice | open the session |
| tab | one agent, or all |
| shift+tab | this project, or all folders |
| esc | close |

`booth search <words>` prints the matches in the shell. The list covers Claude, Gemini and messages between agents. The index at `~/.local/share/booth/search.db` holds a copy of that text, including any secrets in it. Only your user can read it, and you can delete it at any time.

## Files, images and the editor

Type `@` and part of a name to link a project file. The agent gets a link and reads the file itself, so `@.env` works even if git ignores it. ctrl+v adds an image from the clipboard, if the agent takes images. cmd+v works too in a terminal that pastes the path of a saved PNG, such as iTerm. It appears as `[image 1]` with a small preview; delete the marker to leave the image out. ctrl+g opens the prompt in your editor.

## Times

Each message you send, each message from an agent and each action shows the time it was sent or began, with the date when the day changes. Copying leaves times out. What an earlier session replays has none.

## Keys and commands

`/` commands belong to the agent. `:` commands belong to booth.

| Key | What it does |
|---|---|
| enter | send |
| shift+enter or ctrl+j | new line |
| esc | stop the agent |
| ctrl+t, or ← at the start of the prompt | all agents in this window |
| ↑ on an empty prompt | take back the newest queued message, or an earlier prompt |
| ctrl+o | open or fold all tool calls (click one to open just that) |
| ctrl+c twice | quit |
| shift+tab | next mode |
| ctrl+y | copy the newest box |
| page up, page down or wheel | scroll; the wheel over a long prompt scrolls the prompt |
| click, double click in the prompt | move the cursor, select and copy a word |
| shift+arrows in the prompt | select; typing, pasting or deleting replaces the selection |
| ctrl+f | search this conversation |
| `@` | link a file |
| ctrl+v | add an image from the clipboard |
| ctrl+g | open the prompt in your editor |
| drag | select and copy, also in the prompt |
| click `[ Copy ]` | copy the whole box |

| Command | What it does |
|---|---|
| `:find <words>` | jump to the newest match; `:find` again goes to an older one |
| `:review`, `:review <file>` | comment on the last message, or a file |
| `:messages`, `:messages <words>` | what agents said to each other, in every project |
| `:resume`, `:search <words>` | open an earlier session in this window |
| `:new`, `:new <agent>`, `:new <model>`, `:new <model> <name>` | start another agent in this window, under a name if you give one |
| `:model`, `:model <model>` | switch this conversation to another model, also one of another agent |
| `:close` | stop the agent on screen |
| `:handoff <name>` | send a summary of this work to another agent |
| `:name <name>` | rename this agent |
| `:continue` | let paused messages go on |
| `:help` | keys and commands |
| `:reload` | start booth and all its agents again in the same sessions, to use a new version or changed settings |
| `:quit` | close booth and all its agents |

Settings the agent offers, such as `:mode` and `:model`, show up in the list when you type `:`.

## Config

Optional, at `~/.config/booth/config.toml`. `command` is the program and its arguments, run directly without a shell. `mode` is the mode to switch to at the start. `ask_mode` is the mode that asks for permission before changes, used when `:model` moves a conversation to this agent (defaults to `default`; set this for agents whose asking mode has another name, such as OpenCode's `build` when configured to ask). An entry named `claude` or `gemini` replaces the built-in one completely, so set `mode` again if you want it.

```toml
[agents.gemini]
command = ["agy", "acp"]
mode = "auto"

[agents.qwen]
command = ["qwen", "--acp"]
```

Start the second one with `booth qwen`.

Two settings go above the `[agents...]` entries:

```toml
context = "My notes are in ~/notes. Read index.md there first."
status = ["agent", "model", "context", { command = ["/bin/date", "+%H:%M"], every = 30 }]
```

`context` goes to the agent with the first prompt of a new session, never a resumed one. `status` picks what the status line shows, in order: `agent`, `unread`, `model`, `mode`, `context`, `cache`, `usage`, `folder`, or the first line a command prints. It takes more rows when it doesn't fit, and `mode` gets its own row when it's last. `cache` is how long Claude's prompt cache stays warm, worked out from its transcript; other agents don't record it. `usage` is plan limits, and tokens from an agent that doesn't say how full its context is. A command runs without a shell in the project folder every `every` seconds (10 if left out) and has 5 seconds to finish. Give its full path: a relative one would run whatever the project has there.
