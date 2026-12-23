# yu4ji (馭笈)

**An AI coding assistant for computers where you can't install a dev environment. One ~7 MB exe. No install, no Node, no Python, no Docker.**

English · [繁體中文](README.md)

Download zip → unzip → double-click the exe → paste your API key → start using.

![demo](docs/demo.gif)

## In one sentence

**Tell it what you want — it reads and writes your files, runs commands, reads the error output, and fixes itself. Not a chatbot: an assistant that actually does the work.**

## 30-second demo

> **You**: Write an Arduino sketch that blinks an LED once per second.
>
> **yu4ji**:
> 1. `[tool] write_file` → creates `Blink.ino`
> 2. `[tool] bash` → `arduino-cli compile` → error: missing semicolon
> 3. `[tool] edit_file` → adds the semicolon
> 4. `[tool] bash` → compile succeeds
> 5. **model**: done — here's how the sketch works...

Everything runs in one window: the conversation in the middle, each tool call and its result visible as it happens.

## What problem does it solve?

| On a normal school / lab PC | What yu4ji does |
|---|---|
| Can't install VS Code, Python, Docker | **One exe, unzip and run** — no install |
| No admin rights | Not needed |
| AI can only chat, can't touch your files | It **reads and writes your workspace**, runs commands, fixes its own mistakes |
| Afraid the AI deletes something | High-risk actions (delete, flash, symlinks…) need **your explicit confirmation** |
| Teachers worried about copying | **Teaching modes** (explain / hint / answer) + hint counter + export report |

## Who it's for

- **Students**: write code and Arduino/ESP32 projects on school computers in plain language — describe what you want, it does it and fixes errors itself.
- **Teachers**: switch to Hint or Explain mode so the AI guides instead of giving the code away; the export report shows how many hints a student used and how many times they cleared the chat.
- **Anyone on a locked-down PC** who wants AI help without installing a toolchain.

**Not for**: developers who already have VS Code — just use Cline, it's more capable.

## Compared to similar tools

| | yu4ji | Cline | OpenHands | Aider |
|---|---|---|---|---|
| Install | **unzip and run** | VS Code + Node | Docker | Python + pip |
| Needs admin rights | ❌ no | yes | yes | yes |
| Binary size | **7 MB** | ~200 MB | ~2 GB image | depends |
| Switch backends | ✅ one config line | limited | limited | limited |
| Sandbox isolation | ✅ Podman / host, switchable | ❌ | ✅ | ❌ |
| MCP support | ✅ | ✅ | ✅ | partial |

## Quick start

1. Download from [Releases](https://github.com/qbz6282-hub/rust-harness/releases):
   - `coding_tools-vX.Y.Z-windows-x64.zip` (**lite**, 3 MB)
   - `coding_tools-vX.Y.Z-windows-x64-full.zip` (**full**, 65 MB, with portable Git Bash + arduino-cli)
2. Unzip anywhere
3. Open `config.json`, paste your `api_key` (or set `"backend": "generic:ollama"` for a local Ollama), double-click `coding_tools.exe`

## What it is (under the hood)

An AI agent harness written from scratch in Rust (no third-party AI SDK): multi-backend
protocol adaptation, atomic tool primitives, and a container-isolated sandbox.

- **7 built-in tools** — `bash`, `read_file`, `write_file`, `edit_file`, `update_memory`, `web_search`, `fetch_url`
- **Streaming output** — answers appear token by token; a "stop" button (機關停擺) cancels generation and keeps what was produced
- **Thinking mode** — `auto` / `on` / `off`, with a `show_thinking` toggle to show or hide the reasoning
- **Teaching guardrails** — state-hash detection (same action or same error twice → stop and switch to hint mode), human confirmation for high-risk operations (delete, flash, encoded bypass, symlinks)
- **Export report** — includes per-round hints, cumulative hints and a reset log (clearing the chat does not reset the totals)
- **MCP client** — drop any MCP server into `config.json`; its tools appear automatically as `mcp__<server>__<tool>`
- **4 execution environments** — WSL+Podman, Windows+Podman, WSL host, Windows host (Git Bash)
- **Any OpenAI-compatible backend** — OpenRouter, Ollama, LM Studio, DeepSeek, Groq, Together, or a local llama.cpp server
- **Context management** — tool output truncation and whole-turn context trimming
- **Portable** — the full build ships Git Bash and arduino-cli, so Arduino work runs out of the box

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
