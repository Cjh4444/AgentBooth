# booth

**Run your coding agents in one terminal app, and let them talk to each other.**

booth (AgentBooth in full) runs Claude, Gemini and any other agent that speaks [ACP](https://agentclientprotocol.com). You get the same screen, keys and approvals for all of them.

[![The tour of booth: approving a command, reviewing a plan, looking into subagents, and two agents that message each other](docs/demo.gif)](docs/demo.mp4)

<sub>This is `booth tour`, slowed down. The app is real and the agent is a script. Click for the video.</sub>

## What it does

- **Review plans like pull requests.** Comment on single lines of an agent's plan, and it sends you a new one.
- **Run several agents at once.** One is on screen while the others work, and booth tells you which ones need you.
- **Let agents message each other.** Ask one to have another check its work. You don't relay anything, and you can read all they said.
- **See what you approve.** An approval shows everything booth knows about the call. Nothing is preselected, and keys are ignored for the first half second, so you don't answer by accident.
- **Switch models mid-conversation.** Move to another model, even one from another company, and the conversation goes along.
- **Find old conversations.** Search what was said in past Claude and Gemini sessions, and pick one up again.
- **Copy text that works.** You get the original, not the lines as your terminal wrapped them.

## Install

You need macOS, git and [Rust](https://rustup.rs). booth hasn't been tried on Linux, where copying text and pasting images won't work.

```sh
git clone https://github.com/Cjh4444/booth
cd booth
cargo install --path . --locked
```

Then let booth show you around. The tour needs no account, and runs in a folder that is deleted when you quit:

```sh
booth tour
```

booth isn't on crates.io or npm. Packages called `booth` there are something else.

## Start an agent

Each agent has its own program, which you install and sign in to first:

| Agent | Needs | Start it with |
|---|---|---|
| Claude | `npm install -g @agentclientprotocol/claude-agent-acp` | `booth claude` |
| Gemini | Google's Antigravity CLI (`agy`) | `booth gemini` |
| Others that speak ACP | [two lines of config](docs/guide.md#config) | `booth <name>` |

Run it in your project's folder. `booth` alone lets you choose an agent, and `booth --resume` lists your earlier conversations.

## The keys to know

| | |
|---|---|
| enter | send |
| esc | stop the agent |
| shift+tab | next mode, such as plan or auto |
| ctrl+t | all agents in this window |
| ctrl+y | copy the newest box |
| `@` | link a file |
| `:new gemini reviewer` | start a second agent, called reviewer |
| `:model` | switch to another model |
| `:messages` | what agents said to each other |
| `:help` | everything else |

Commands with `:` are booth's, and those with `/` belong to the agent. The [guide](docs/guide.md) covers every feature, key and setting.

## Security

- **Agents run as you.** booth passes on their approval requests but doesn't sandbox them. Claude and Gemini start in `auto` mode, where they ask less often; set another `mode` in the config if you don't want that.
- **Agents can influence each other.** One that was misled by a web page or a file can pass that on in a message. Messages are marked as requests from another agent, not from you, but that is advice to a model and not a guarantee. booth approves its own messaging tools without asking.
- **Conversations are copied in plain text.** The search index and the messages between agents are in `~/.local/share/booth`, readable only by your user, and hold any secrets that were in them.

Please report a security problem privately, with "Report a vulnerability" on the repo's Security tab, and not in a public issue. While I am a security student and tried to keep security in mind throughout this project, I make no guarantees about the harness's security.

## Contributing

Work happens on the `dev` branch, so please open pull requests against that. `main` is the version to install.

`just check`, `just test` and `just clippy` must pass, and `just smoke` drives the real app in tmux. The design rules are in [AGENTS.md](AGENTS.md), and the [roadmap](ROADMAP.md) says what may come next.

## License

[MIT](LICENSE)
