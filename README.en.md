# yu4ji (馭笈)

**A 7 MB single-binary AI coding agent. No install, no Node, no Python, no Docker.**

English · [繁體中文](README.md)

Download zip → unzip → double-click the exe → paste your API key → done.

> Built for computers where you **can't install a dev environment**: school labs, library PCs,
> locked-down work machines. No admin rights needed. No Python virtualenv left behind.

<!-- Replace with your GIF: ~30s showing "ask → model edits file → run → success" -->
![demo](docs/demo.gif)

## Why not just use Cline / OpenHands / Aider?

| | yu4ji | Cline | OpenHands | Aider |
|---|---|---|---|---|
| Install | **unzip and run** | VS Code + Node | Docker | Python + pip |
| Needs admin rights | ❌ no | yes | yes | yes |
| Binary size | **7 MB** | ~200 MB | ~2 GB image | depends |
| Switch backends | ✅ one config line | limited | limited | limited |
| Sandbox isolation | ✅ Podman / host, switchable | ❌ | ✅ | ❌ |
| MCP support | ✅ | ✅ | ✅ | partial |

**Good for**: students and users on managed machines who want an AI coding agent without
installing a toolchain.
**Not for**: developers who already run VS Code — just use Cline, it's more capable.

## What it is

An AI agent harness written from scratch in Rust (no third-party AI SDK). It implements
multi-backend protocol adaptation, atomic tool primitives, and a container-isolated sandbox
directly against the wire format.

- **6 built-in tools** — `bash`, `read_file`, `write_file`, `edit_file`, `web_search`, `fetch_url`
- **MCP client** — drop any MCP server into `config.json`; its tools appear automatically as
  `mcp__<server>__<tool>`
- **4 execution environments** — WSL+Podman, Windows+Podman, WSL host, Windows host (Git Bash)
- **Any OpenAI-compatible backend** — OpenRouter, Ollama, LM Studio, DeepSeek, Groq, Together,
  or a local llama.cpp server. One config line to switch.
- **Context management** — tool output truncation and whole-turn context trimming, so long
  sessions don't blow the window
- **Portable** — the full build ships Git Bash and arduino-cli, so Arduino work runs out of the box

## Quick start

1. Grab `*-windows-x64.zip` from [Releases](https://github.com/qbz6282-hub/rust-/releases/latest)
   (3 MB lite, 65 MB full with portable Git Bash + arduino-cli)
2. Unzip anywhere, copy `config.example.json` to `config.json`
3. Set `api_key` (or point `base_url` at `http://localhost:11434` for Ollama), double-click `coding_tools.exe`

## MCP example

```json
"mcp_servers": {
  "filesystem": {
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "C:/your/workspace"]
  }
}
```

## Status

Personal project, actively developed. Written by a vocational high school student in Taiwan.
Issues and PRs welcome — but expect a small codebase that favours clarity over feature count.

## License

MIT
