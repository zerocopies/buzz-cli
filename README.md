# Buzz

A privacy-first AI chat CLI. Talk to a local, on-device model by default; bring your own API key for a cloud provider and use it only when you choose to, or when a message is complex enough that Buzz suggests it.

Runs entirely from your terminal — type a message, get a reply, same feel as GitHub Copilot CLI or Gemini CLI. No account required to use the local model.

---

## Why

Most AI chat tools send everything you type to someone else's server. Buzz defaults the other way: your messages stay on your machine unless you explicitly route them to the cloud, or your message contains something Buzz decides is complex enough to be worth it.

Buzz also actively watches for things you probably don't want leaving your device — API keys, SSNs, credit card numbers, emails, phone numbers, IP addresses, and a few sensitive keywords — and forces those messages to stay local automatically, regardless of your provider setting.

---

## Requirements

- Rust 1.75+ (to build)
- A local GGUF model file. Not included in the repository — GGUF files typically run 500MB–5GB, too large for git. See "Getting a model" below.
- Optionally, your own API key for a cloud provider, if you want cloud fallback for complex questions. Buzz currently supports bring-your-own-key for Groq, Gemini, Hugging Face, and BazaarLink — use whichever you already have an account with.

---

## Getting a model

Buzz needs one `.gguf` model file on disk before local chat will work. This is a one-time download.

Buzz's engine has been verified working against these architectures — any official (non-uncensored, non-abliterated) instruct model in one of these families should run correctly:

| Family | Tested size | Notes |
|---|---|---|
| **Qwen2.5 / Qwen2.5-Coder** | 1.5B, 3B | Recommended default — smallest, fastest on ordinary laptop hardware |
| **Llama 3.1 / 3.2** | 3B, 8B | Also fully supported |

The easiest way — Buzz downloads it for you, resumable and SHA-256-verified:

```bash
buzz models pull qwen2.5-coder-1.5b          # downloads into ~/.buzz/models
buzz models pull qwen2.5-coder-1.5b --set    # ...and points your config at it
buzz models list                             # see the full catalog
```

Downloads land in `~/.buzz/models` and are **resumable** — an interrupted pull continues from where it stopped instead of restarting. Buzz computes the file's SHA-256 while downloading, verifies it against a pinned hash when one exists, and otherwise records it in a `.sha256` sidecar next to the model so you can compare it against the upstream checksum yourself. Honest caveat: the catalog's pinned hashes are not yet populated, so verification today means *recorded and reported*, not *pre-verified against a known-good value*.

You can still download manually if you prefer:

```bash
huggingface-cli download Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF qwen2.5-coder-1.5b-instruct-q4_k_m.gguf --local-dir ~/.buzz/models
```

If you don't have `huggingface-cli` installed:

```bash
pip install -U huggingface_hub[cli]
```

Or download any GGUF file for these architectures directly from your browser (e.g. [huggingface.co/Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF](https://huggingface.co/Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF)) and save it anywhere on disk — the exact folder doesn't matter, you'll point Buzz at it during setup.

**Stick to official model repos** (`Qwen/`, `meta-llama/`, or well-known quantizers like `bartowski`/`unsloth` mirroring an official base model) rather than "uncensored" or "abliterated" variants — those are deliberately modified to strip the model's safety training, which isn't what you want for a general-purpose assistant. A `Q4_K_M` quantization is a good balance of size and quality for most machines.

---

## Install

```bash
git clone <this-repo-url>
cd buzz-cli
cargo install --path buzz-cli
cargo install --path buzz-gateway
```

This builds Buzz and installs it to your Cargo bin directory (usually `~/.cargo/bin`, which should already be on your `$PATH`). Once installed, `buzz-cli` works from any directory.

**Both binaries are needed**: `buzz-cli serve` execs a sibling `buzz-gateway` binary from the same directory, so installing only `buzz-cli` means the `serve` subcommand fails with "buzz-gateway binary not found".

---

## First run

```bash
buzz-cli --setup
```

Walks you through:
- API keys for any cloud providers you want (press Enter to skip any of them)
- The path to your downloaded local model file
- A daily spending budget (defaults to $5.00, only applies to cloud usage)

You can re-run `--setup` any time, or change individual settings later from inside a chat (see below).

---

## Using it

```bash
buzz-cli
```

Starts an interactive chat. Type a message, press Enter, get a reply.

```
Buzz — type a message, /settings, /provider <name>, /privacy <text>, /audit, /insights, /reset, or /quit

> what's a good name for a coffee shop?
[local] simple query (complexity=1)
...reply...
(18 tokens · $0.000000 this reply · 18 tokens · $0.000000 total)
```

The tag before each reply (`[local]`, or the name of whichever provider ran it) shows where that message actually ran, and why. The line after each reply shows token usage and cost — both for that message and running totals for the session.

### One-shot mode

```bash
buzz-cli "what is the capital of France?"
```

Sends a single prompt, prints the answer, exits. No conversation memory. Add `--show-routing` to see the routing decision without opening a full chat.

### In-chat commands

| Command | What it does |
|---|---|
| `/settings` | Show current provider keys (masked), model path, and budget |
| `/settings <provider\|model\|budget> <value>` | Set your own API key for a provider, or change the model path / budget, without leaving the chat |
| `/provider <name>` | Route the *next* message only to a specific provider (`local` or one of your configured cloud providers) — routing then returns to automatic |
| `/privacy <text>` | Run the sensitivity scan on arbitrary text and show exactly what it flags — never sends anything anywhere |
| `/insights` | Aggregate your audit log into routing insights — local-vs-cloud split, actual spend, estimated savings from local routing, sensitivity forced-local count, today's totals |
| `/reset` | Clear conversation memory and the response cache |
| `/stats` | Show session token and spend totals |
| `/quit` or `/exit` | Leave |

While a reply is streaming, press **ESC** (or Ctrl+C) to abort it — you keep what already streamed, nothing further is generated or billed. (Streaming providers — local, Groq, Gemini — honor the abort; HuggingFace has no streaming API and cannot be interrupted mid-reply.)

Example — adding your own key for a provider without re-running setup:
```
> /settings groq your_own_api_key_here
groq key updated
```

Buzz currently recognizes `groq`, `gemini`, `hf`, and `bazaarlink` (alias `bz`) as provider names — use `/settings` (with no arguments) to see the exact list and your current status for each.

### Conversation memory

Cloud providers are stateless, so every message you send them includes the full conversation so far — which means multi-turn memory works the same whether a message runs locally or in the cloud, and switching providers mid-conversation no longer loses context. `/reset` clears it.

The local engine keeps the same memory in its KV cache instead (only your latest message is fed to it). Either way, memory never leaves your machine unless that specific message is routed to the cloud.

---

## How routing works

Every message is checked in this order:

1. **Sensitive content check** — if the message matches a pattern for an SSN, email, phone number, Luhn-valid credit card, API key/token (known vendor prefixes like `sk-`, `ghp_`, `AKIA`, plus high-entropy unprefixed tokens), IP address, or a sensitive keyword (password, secret, credential, etc.), it would be forced local. Because cloud providers receive the whole conversation, the scan covers **everything that would leave the machine** — an earlier sensitive turn affects later messages too. Use `/privacy <text>` to see exactly what the scan flags before you send anything.

   **Redact-and-restore** (on by default via `redact_before_cloud = true` in `~/.buzz/config.toml`): when the sensitive content is typed entities — emails, SSNs, cards, keys, IPs, phones — and not free-text keyword signals, Buzz doesn't force the message local. It replaces each entity with a typed placeholder (`[EMAIL_1]`, `[SSN_1]`, …), sends the placeholder version to the cloud provider, and swaps the real values back into the reply after it arrives, locally. The mapping table never leaves your machine. You get cloud quality on sensitive mail-merge-style prompts without the raw values ever being transmitted. If the sensitivity is keyword-based ("my password is…") rather than a detectable entity, the message still goes fully local — Buzz can only redact what it can reliably detect.
2. **Manual override** — if you just ran `/provider <name>`, that applies to this one message.
3. **Complexity** — short, simple messages stay local; longer or more complex ones may route to your configured cloud fallback provider, if one is set up.

This is a **default policy**, not a network-level guarantee — Buzz doesn't block your machine from reaching the internet. If you explicitly choose a cloud provider, or a message routes there by the complexity heuristic, that message really is sent to that provider's servers. What Buzz guarantees is that it won't send something *by default* that looks sensitive, and it always shows you which provider handled each message so you can see exactly what happened.

---

## buzz-gateway — HTTP server

If you want to point an existing OpenAI-compatible client (a script, an IDE plugin, anything that speaks the `/v1/chat/completions` shape) at Buzz instead of using the CLI directly, `buzz-gateway` is a loopback-only HTTP server that exposes the same routing, budget, and audit logic as the CLI.

It is **not** a separate credential store or a second install — it reads the same `~/.buzz/config.toml` (provider keys, local model path, daily budget) and writes to the same audit log the CLI does. Anything you've already configured via `buzz-cli --setup` works with the gateway with no extra setup.

### Starting it

```bash
buzz-cli serve --port 8787   # 8787 is the default; --port is optional
```

This execs a sibling `buzz-gateway` binary (built alongside `buzz-cli` by the same `cargo build --release`). On startup it prints the URL and where it wrote a fresh bearer token:

```
✓ listening on http://127.0.0.1:8787
  POST /v1/chat/completions
  Authorization: Bearer <token from /home/you/.buzz/gateway.token>
```

**Loopback-only, hardcoded** — the bind address is `127.0.0.1`, not configurable via flag or env var. It is not reachable from another machine, full stop. Only the port is configurable.

### Pointing a client at it

Read the token from `~/.buzz/gateway.token` (a fresh one is issued on every `serve` restart) and use it as a bearer token against the base URL:

```bash
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $(cat ~/.buzz/gateway.token)" \
  -H "Content-Type: application/json" \
  -d '{"model": "buzz", "messages": [{"role": "user", "content": "hi"}], "stream": false}'
```

Any OpenAI-compatible client library works the same way: base URL `http://127.0.0.1:8787/v1`, API key = the contents of `~/.buzz/gateway.token`. Both streaming (`"stream": true`, server-sent events) and non-streaming requests are supported.

### What it actually does — and doesn't

- **Routing**: every request goes through the same `decide_route` sensitivity/complexity logic and provider dispatch the CLI uses — sensitive content still forces local, regardless of the `model` field in the request.
- **Budget**: cloud calls still count against the same daily budget cap in `~/.buzz/config.toml`, reserved before the call and committed or released after, same as the CLI.
- **Audit**: every request is written to the same hash-chained, tamper-evident audit log (`buzz-cli audit export` / `audit verify` cover gateway traffic too, not just CLI traffic).
- **Auth**: a random 256-bit token, written to `~/.buzz/gateway.token` with owner-only (`0600`) file permissions, checked in constant time. That's the whole auth model — no user accounts, no scopes, no TLS termination built in.
- **What this is not**: loopback-only bind and token auth are a *default policy*, same honesty standard as the routing section above — this describes what the gateway actually does (bind to 127.0.0.1, require a bearer token, log what it served), not a network-level security guarantee. If you reverse-proxy it, put it behind something that terminates TLS and adds real access control first.
- If the gateway process dies, it does not restart itself — run it under systemd (`buzz-gateway.service`, installed by the release tarball's `install.sh`) with `Restart=on-failure` for anything beyond ad hoc local use.

### Getting it

A tagged `v0.1.0` release exists; pushing a `v*` tag triggers a GitHub Actions workflow that builds `buzz-cli` and `buzz-gateway`, stages both binaries plus the systemd unit and installer into a `buzz-gateway-<version>-linux-<arch>.tar.gz`, and attaches it to the release. Linux-only for now — the packaged systemd unit is Linux-specific.

---

## Compliance & verification (planned)

Everything above is Buzz telling you what it did, in the moment. There's a companion project, `sovereignty-attestor`, that can go further: it produces a signed, tamper-evident report proving — after the fact, independently checkable — that a given session's sensitive messages actually stayed local. It exists as its own crate today but isn't wired into Buzz yet, so this is a documented direction, not a current feature. If provable compliance reporting matters for your use case, treat this as roadmap, not something to rely on yet.

---

## Caching

If you ask the same question twice in one session, the second time is instant and free — Buzz reuses the earlier answer instead of generating (or paying for) it again. Matching ignores case and extra whitespace, so `hi?` and `hi ?` hit the same entry, and a **semantic layer** also catches close paraphrases: questions are compared by character-trigram similarity, and a stored answer is reused when a new question is ≥ 90% similar. The threshold is deliberately strict — a false hit serves a wrong answer for free, which is worse than a miss that costs one generation. The cache holds the last 256 distinct questions per session:

```
> hi who are you?
[local] simple query (complexity=1)
...reply... (20 tokens · $0.000000 this reply · 20 tokens · $0.000000 total)

> hi who are you?
[cached] repeated question — reusing earlier answer, no cost
...same reply... (20 tokens · $0.000000 this reply — served from cache · ...)

> hi, who are you exactly?
[cached] similar question — reusing earlier answer, no cost
...same reply...
```

`/reset` clears the cache along with conversation memory.

---

## Local-draft → cloud-refine

When a message runs locally, Buzz offers one-keypress refinement: `Refine this answer with groq? [y/N]` (the provider is the first cloud fallback you have a key for). Saying yes sends the conversation — with redact-and-restore applied if it contains typed sensitive entities — to that provider and swaps the improved answer in for the local draft. Saying no (or a failed refine) keeps the local draft untouched. You decide per turn exactly what leaves, and the spend is small because only already-generated answers get polished.

---

## Audit log

Every routing decision is written to a hash-chained, tamper-evident audit log. Three ways to read it:

```bash
buzz audit export --from 2025-01-01 --to 2025-01-31   # dated export
buzz audit verify                                     # check the hash chain
buzz audit live                                       # tail it as traffic happens
```

`buzz audit live` prints each entry as it lands — routing decisions, costs, sensitivity flags — which makes the gateway/compliance story tangible: run it next to `buzz-gateway` and watch every request's local-vs-cloud outcome in real time. Inside a chat session, `/insights` aggregates the same log into numbers: local-vs-cloud split, actual spend, estimated savings versus all-cloud, and how often sensitivity forced local.

---

## Project structure

```
buzz-cli/
├── buzz-cli/       — the CLI application (this is what you install and run)
├── buzz-core/      — routing logic, privacy detection, shared config types, audit log
├── buzz-gateway/   — the `buzz-cli serve` HTTP server (see buzz-gateway section above)
└── Cargo.toml      — workspace root
```

Buzz's local inference runs on [qfz3-engine](https://github.com/zerocopies/qfz3), a separate zero-copy inference engine (model weights are memory-mapped, not copied into memory) that Buzz depends on for on-device generation.

---

## Troubleshooting

**"Could not load the local model"** — your configured model path doesn't point to a real file. Run `buzz-cli --setup` or `/settings model <path>` inside a chat to fix it. You need to have already downloaded a `.gguf` file yourself (see Requirements above).

**"No API key configured"** — you tried to use a cloud provider that doesn't have a key set. Use `/settings <provider> <key>` to add one.

---

## License

See [LICENSE](LICENSE).
