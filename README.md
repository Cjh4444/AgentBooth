# AgentBooth (`booth`)

A terminal app, written in Rust, that runs any [ACP](https://agentclientprotocol.com) coding agent. Each terminal window holds one agent. AgentBooth draws the whole window itself, so scrolling, selecting, buttons and copying work the same in any terminal. It copies with `pbcopy`, so copying needs macOS.

It is a local tool and isn't published to crates.io or npm.

## Install

With Rust and [`just`](https://github.com/casey/just) installed, run this in the repo:

```sh
just install
```

## Start an agent

booth has two agents built in. Each needs its own program on your `PATH`, already signed in.

| Command | Agent | Program it runs |
|---|---|---|
| `booth` or `booth claude` | Claude | `claude-agent-acp` |
| `booth gemini` | Gemini | `agy acp` |

Both start in `auto` mode if the agent offers it. When you quit, booth prints the command that picks the session up again (`cd -- <folder> && booth claude --resume <session>`).

## Find an earlier session

`booth claude --resume` without a session lists earlier ones to choose from. Name the agent first: in `booth --resume gemini`, `gemini` is read as a session. Inside booth, `:resume` opens the same list and `:search <words>` searches it. The chosen session replaces the one in the window. If that would drop running work, queued prompts, an unsent review or an unsent prompt, booth asks you to press enter again.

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

## Name and message agents

Each window gets a name: `claude`, `gemini`, then `claude-2` and so on. Choose one with `booth --name reviewer`, or rename it later with `:name reviewer`. A name is 1 to 24 lowercase letters, digits or dashes.

Agents open in the same project (the same git repository, or the same folder outside one) can message each other. Ask in plain words, for example "ask reviewer to check this diff". An idle agent is woken when mail arrives. booth approves its own messaging tools without asking you. Everything else the receiving agent wants to do still follows its own approvals.

`:messages` shows what the agents said to each other, and `:messages <words>` searches it. A thread pauses after 10 messages until you type `:continue`. Messages are kept in `~/.local/share/booth/booth.db`.

`:handoff <name>` asks this agent for a summary of the work and sends it to another agent in the project. If the agent can't write one, for example at a usage limit, booth sends your last five prompts and the names of the changed files instead. Either way you see exactly what was sent. The other agent may belong to another company.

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

## Keys and commands

`/` commands belong to the agent. `:` commands belong to booth.

| Key | What it does |
|---|---|
| enter | send |
| shift+enter or ctrl+j | new line |
| esc | stop the agent |
| ctrl+c twice | quit |
| shift+tab | next mode |
| ctrl+y | copy the newest box |
| page up, page down or wheel | scroll |
| ctrl+f | search this conversation |
| `@` | link a file |
| ctrl+v | add an image from the clipboard |
| ctrl+g | open the prompt in your editor |
| drag | select and copy |
| click `[ Copy ]` | copy the whole box |

| Command | What it does |
|---|---|
| `:find <words>` | jump to the newest match; `:find` again goes to an older one |
| `:review`, `:review <file>` | comment on the last message, or a file |
| `:messages`, `:messages <words>` | what agents said to each other |
| `:resume`, `:search <words>` | open an earlier session in this window |
| `:handoff <name>` | send a summary of this work to another agent |
| `:name <name>` | rename this agent |
| `:continue` | let paused messages go on |
| `:help` | keys and commands |
| `:reload` | start booth and the agent again in this session, to use a new version or changed settings |
| `:quit` | close booth |

Settings the agent offers, such as `:mode` and `:model`, show up in the list when you type `:`.

## Config

Optional, at `~/.config/booth/config.toml`. `command` is the program and its arguments, run directly without a shell. `mode` is the mode to switch to at the start. An entry named `claude` or `gemini` replaces the built-in one completely, so set `mode` again if you want it.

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
