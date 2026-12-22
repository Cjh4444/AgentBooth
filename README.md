# acpx

A terminal app, written in Rust, that runs any [ACP](https://agentclientprotocol.com) coding agent. Each terminal window holds one agent. acpx draws the whole window itself, so scrolling, selecting, buttons and copying work the same in any terminal. It copies with `pbcopy`, so copying needs macOS.

It is a local tool and isn't published to crates.io or npm.

## Install

With Rust and [`just`](https://github.com/casey/just) installed, run this in the repo:

```sh
just install
```

## Start an agent

acpx has two agents built in. Each needs its own program on your `PATH`, already signed in.

| Command | Agent | Program it runs |
|---|---|---|
| `acpx` or `acpx claude` | Claude | `claude-agent-acp` |
| `acpx gemini` | Gemini | `agy acp` |

Both start in `auto` mode if the agent offers it. When you quit, acpx prints the command that picks the session up again (`acpx claude --resume <session>`).

## Name and message agents

Each window gets a name: `claude`, `gemini`, then `claude-2` and so on. Choose one with `acpx --name reviewer`, or rename it later with `:name reviewer`. A name is 1 to 24 lowercase letters, digits or dashes.

Agents open in the same project (the same git repository, or the same folder outside one) can message each other. Ask in plain words, for example "ask reviewer to check this diff". An idle agent is woken when mail arrives. acpx approves its own messaging tools without asking you. Everything else the receiving agent wants to do still follows its own approvals.

`:messages` shows what the agents said to each other, and `:messages <words>` searches it. A thread pauses after 10 messages until you type `:continue`. Messages are kept in `~/.local/share/acpx/acpx.db`.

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

`/` commands belong to the agent. `:` commands belong to acpx.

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
| drag | select and copy |
| click `[ Copy ]` | copy the whole box |

| Command | What it does |
|---|---|
| `:find <words>` | jump to the newest match; `:find` again goes to an older one |
| `:review`, `:review <file>` | comment on the last message, or a file |
| `:messages`, `:messages <words>` | what agents said to each other |
| `:name <name>` | rename this agent |
| `:continue` | let paused messages go on |
| `:help` | keys and commands |
| `:quit` | close acpx |

Settings the agent offers, such as `:mode` and `:model`, show up in the list when you type `:`.

## Config

Optional, at `~/.config/acpx/config.toml`. `command` is the program and its arguments, run directly without a shell. `mode` is the mode to switch to at the start. An entry named `claude` or `gemini` replaces the built-in one completely, so set `mode` again if you want it.

```toml
[agents.gemini]
command = ["agy", "acp"]
mode = "auto"

[agents.qwen]
command = ["qwen", "--acp"]
```

Start the second one with `acpx qwen`.
