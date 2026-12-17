# Toolcase Gateway (`toolcase-gateway`)

[![Rust](https://img.shields.io/badge/rust-1.74%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Zero Async](https://img.shields.io/badge/runtime-zero--async-success.svg)](docs/SYSTEM_DESIGN.md)
[![MCP Compliant](https://img.shields.io/badge/mcp-compliant-brightgreen.svg)](docs/ARCHITECTURE.md)

**A high-performance, zero-async Rust AI and tool gateway running as a local sidecar between agent runners, developer IDEs, SDKs, and upstream AI engines.**

Toolcase Gateway sits transparently on loopback (`127.0.0.1:28130`), unifying multi-provider AI routing, automatic tool normalization, model failover cascades, decision evaluation, and native Model Context Protocol (MCP) coordination into a single lightweight binary with no heavy async runtime.

---

## Highlights of Toolcase Gateway

| What you get | Why it matters |
| :--- | :--- |
| **Tool-name casing repair** | Strict tool-calling clients keep working when upstreams lowercase function names |
| **Automatic model failover** | `429` / `503` / credit errors are retried on fallback models before the client sees them |
| **Native MCP server** | `stdio`, SSE and Streamable HTTP for Claude Desktop, Cursor, Windsurf, Antigravity |
| **Multi-provider routing** | OpenAI-compatible, Prism, Jev decisions and Muse AI behind one local endpoint |
| **Web dashboard** | Change keys, targets and fallbacks live at `/dashboard`, no restart |
| **Fail-closed security** | Loopback by default, masked secrets, encrypted local storage |
| **Optional modules** | Add your own providers only if you need them |

### 1. Transparent Tool-Name Casing Drift Repair
Upstream LLMs and proxies frequently alter function or tool names during completion generation (e.g., lowercasing `SearchCodebase` → `searchcodebase`), breaking strict tool-calling clients and IDE extensions. Toolcase Gateway inspects original client tool definitions and transparently restores original tool casings in streaming chunks on the fly.

### 2. Multi-Candidate Model Failover Cascade
When an upstream provider hits rate limits (`429`), temporary outages (`503`), or context window limits, the gateway intercepts the failure **before** committing bytes to downstream clients. It automatically retries through configured fallback models and account pools seamlessly, ensuring uninterrupted agent execution.

### 3. Native Model Context Protocol (MCP) Control Plane
First-class support for the Model Context Protocol across all three official transport standards:
- **`stdio`**: Local IDE execution (`toolcase-gateway --mcp`) for Claude Desktop, Cursor, Windsurf, and Antigravity.
- **`SSE`**: HTTP Server-Sent Events (`GET /mcp/sse`) for real-time remote agent streaming.
- **`Streamable HTTP`**: Modern bidirectional JSON-RPC 2.0 exchange (`POST /mcp`).

Agents can query system metrics, inspect active routes, test connectivity, and orchestrate tools through standard MCP primitives.

### 4. Zero-Async Native Rust Architecture
Built on standard-library blocking networking (`std::net`, `std::thread`) with no `tokio`, `async-std`, or futures runtime:
- A single small, statically linked release binary with no runtime to install.
- Simple, predictable threading model that is easy to audit.
- Memory safety enforced at compile time with `#![forbid(unsafe_code)]`.

### 5. Multi-Provider AI Subsystems
- **Prism & OpenAI-Compatible Gateways** (`/omniroute`, `/v1/chat/completions`): Transparent token handling, multi-account rotation, and reasoning effort parameter injection.
- **Jev AI Decision Engine** (`/jev/v1/systemone`, `/jev/v1/decisions`): Structured decision scoring and classification with account pooling, round-robin rotation, and credit-limit cooldown windows.
- **Muse AI Confidential VM Subsystem** (`/muse-ai/v1/*`): Encrypted Noise XX WebSocket sessions to confidential VMs, conversational multi-turn chat continuity, image synthesis, and text-to-video pipelines with Sentinel auto-approvals.

### 6. Interactive Web Dashboard & Hot Reconfiguration
Embedded web control center at `http://127.0.0.1:28130/dashboard` (`Gateway v0.4.1` in sidebar footer):
- Live routing inspector, fallback configuration, and latency/uptime metrics.
- Hot credential and pool updates without restarting the gateway process.
- Transactional persistence to the encrypted database repository (SQLite), keeping repository `.env` strictly reserved for server binding.
- Module-scoped SQLite tables (`mod_<id>__<table>`) inside `gateway.db`, auto-provisioned from `module.json` (`database.tables`) and inspectable/creatable live under **Module Database Tables (`gateway.db`)** in `/dashboard#view-modules`.
- Pooled HTTP client connections (`ureq::Agent`) for upstream failover cascades and loopback module forwarding, plus low-overhead `stdio-stream` module transport.

### 7. Fail-Closed Security, Per-Module Scoped MCP & Loopback/Tunnel Guard (`v0.18.1`)
- Loopback-only binding (`127.0.0.1`) by default; optional constant-time API key / Bearer authentication (`GW_API_KEY` / `GW_API_KEYS`) for API and MCP routes alongside Admin UI session login.
- Two-tier per-client token-bucket API rate limiter (`429 Too Many Requests` + `Retry-After` & `X-RateLimit-*` headers) with bounded client table (`4,096` IPs + 64-stripe overflow), Slowloris `15s` header-read timeout cap, and global connection/byte admission caps.
- Strict MCP `tools/call` JSON Schema argument validation (`-32602 Invalid params`) and fail-closed Muse image/video input & output contracts (image endpoints only complete with verified image links, video endpoints only complete with verified video links, failed jobs clear URLs and redact credentials/tokens).
- Header injection prevention (rejects `CR`, `LF`, `NUL`), HTTP request smuggling defense, and embedded SQLite with AES-256-GCM envelope encryption.
- Muse REST and Noise WebSocket connections support HTTP/HTTPS `CONNECT` proxy tunneling (`GW_MUSEAI_PROXY_URL` or per-account `proxy_url`; use a **US-region** proxy for Muse video generation).

### 8. Optional Modules (Only If You Need Them)
Modules are an optional extra, not required to use the gateway. If you need a custom provider or workflow, the gateway provides an optional **modular plugin system**:
- Author or drop custom adapters into `./addons/<id>/` or `$GW_STATE_DIR/modules/<id>/`.
- Isolated out-of-process execution (`stdio-stream` child process or loopback HTTP) preventing module crashes from impacting the core gateway.
- Dedicated URL prefix routing (e.g. `/custom/my-adapter/*`).

---

## Architecture

```mermaid
flowchart TD
    Client["Client / IDE / AI Agent"] --> Gateway["toolcase-gateway (127.0.0.1:28130)"]
    Gateway --> Dispatcher{"Core Dispatcher (src/routes/)"}

    Dispatcher -->|"/omniroute, /v1/chat/completions"| OmniRoute["OmniRoute: Failover & Tool Casing Repair"]
    Dispatcher -->|"/mcp, /mcp/sse"| MCP["MCP Control Plane (stdio / SSE / HTTP)"]
    Dispatcher -->|"/dashboard, /api/v1/dashboard/*"| Dashboard["Web Dashboard & Control API"]
    Dispatcher -->|"/jev/v1/*"| Jev["Jev Decision Engine: Account Pool Cascade"]
    Dispatcher -->|"/muse-ai/v1/*"| Muse["Muse CVM: Noise WS & Video Synthesis"]
    Dispatcher -->|"/custom/*, /modules/*"| Modules["Optional Addons & Modules (Isolated Subprocess)"]

    OmniRoute --> UpstreamLLM["External LLM Upstreams"]
    Jev --> UpstreamJev["Jev / OpenRouter Failover Pool"]
    Muse --> UpstreamMuse["Confidential VM (CVM)"]
    Modules --> Subprocesses["Local Provider Adapters / Scripts"]
    Dashboard & Gateway --> EncryptedDB[("Encrypted Database (SQLite / AES-256-GCM)")]
```

---

## Installation

### Prerequisites
- Rust 1.74+ (`cargo` and `rustc`)

### Build from Source
```bash
git clone https://github.com/giauphan/toolcase-gateway.git
cd toolcase-gateway
cargo build --release
```

The compiled binary will be placed at `target/release/toolcase-gateway` (~350 KB, stripped, LTO).

### Runtime Modes

| Mode | Typical build | Selection |
| :--- | :--- | :--- |
| `development` | `cargo build` / `cargo run` | default for debug builds |
| `production` | `cargo build --release` | default for release builds |

Explicit selection uses `--mode <development|production>` or `GATEWAY_ENV`
(`GW_ENV` is accepted as a fallback). Precedence:
`--mode` > `GATEWAY_ENV` > `GW_ENV` > build profile.

Production mode fails closed when `GW_ENCRYPTION_KEY` is empty; there is no
plaintext opt-out. Credentials written as plaintext by older builds are
re-encrypted at startup once a key is configured.

```bash
cargo run                                  # development
cargo run -- --mode production             # production mode, debug binary
cargo build --release                      # optimized production binary
./target/release/toolcase-gateway          # production by default
```

---

## Quick Start

### 1. Launch the Gateway
Start the binary (binds to `127.0.0.1:28130` and initializes local database storage):
```bash
./target/release/toolcase-gateway
```
*(Production: copy `.env.example` to `.env` and set `GW_ENCRYPTION_KEY`; production mode fails closed without it.)*

Production mode requires AES-256-GCM credential envelope encryption at rest in SQLite. Generate a master encryption key:
```bash
cp .env.example .env
# Generate a secure 256-bit encryption key
openssl rand -hex 32
# Alternative: python3 -c "import secrets; print(secrets.token_hex(32))"
```
Add it to your `.env` file before launching:
```bash
GW_ENCRYPTION_KEY=<generated_hex_key>
```

> [!NOTE]
> Currently, there isn't a dedicated standalone file in the root that only generates the key—the existing `--generate-key` flag is built into the gateway seeder:
> ```bash
> # In 1 command (generates key into .env AND seeds the database):
> python3 scripts/seed_gateway.py --generate-key
> # Or via the shell wrapper:
> ./scripts/seed_gateway.sh --generate-key
> ```

### 2. Configure via the Web Dashboard
Open `http://127.0.0.1:28130/dashboard` in your browser. All operational proxy routing, targets, fallbacks, provider credentials, and modules are configured dynamically in the UI and persisted to the database repository:
- **Upstream Target & Port**: Set your upstream LLM host and port (e.g. `127.0.0.1:8080`).
- **Fallback Models**: Configure candidate fallback models (e.g. `gpt-4o-mini,claude-3-5-sonnet`) for automatic retry cascades on `429`/`503` errors.
- **Provider Credentials**: Enter account keys and tokens for Jev AI, OpenRouter, and Muse AI with automatic masking.

### 3. Route Client Traffic
Point your IDE extensions, agent runner, or OpenAI-compatible client to Toolcase Gateway:
```bash
curl http://127.0.0.1:28130/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer test" \
  -d '{
    "model": "default",
    "messages": [{"role": "user", "content": "Hello via Toolcase Gateway!"}]
  }'
```

---

## Model Context Protocol (MCP) Usage (`v0.17.0+` / `v0.18.1+`)

Toolcase Gateway supports **both** a global aggregated MCP plane (`/mcp`) and **isolated, zero-leakage per-module MCP control planes** (`/mcp/<module_id>`) across `core`, built-ins (`omniroute`, `muse`, `jev`), and every installed personal module (`proxy-guard`, `muse-ai`, `colab-cron`, `daily-news`, `gemini-web-module`, `facebook-suite`, `tiktok-studio`, `mcp-connect-gemini-web`):

| Scope | Streamable HTTP (`2025-11-25`) | Legacy SSE | Headerless Path-Token | CLI `stdio` |
| :--- | :--- | :--- | :--- | :--- |
| **Global (all modules)** | `POST /mcp` | `GET /mcp/sse` | `POST /mcp/t/<token>` | `--mcp` |
| **Core Admin (`gateway_*`)** | `POST /mcp/core` | `GET /mcp/core/sse` | `POST /mcp/core/t/<token>` | `--mcp --module core` |
| **Per-Module Isolated** | `POST /mcp/<module_id>` | `GET /mcp/<module_id>/sse` | `POST /mcp/<module_id>/t/<token>` | `--mcp --module <module_id>` |
| **Built-in Aliases** | `/omniroute/mcp`, `/muse-ai/mcp`, `/jev/mcp` | `<alias>/sse` | `/mcp/<id>/t/<token>` | `--mcp --module <id>` |

### Stdio Mode (Claude Desktop, Cursor, Windsurf)
```json
{
  "mcpServers": {
    "proxy-guard": {
      "command": "/path/to/toolcase-gateway",
      "args": ["--mcp", "--module", "proxy-guard"]
    }
  }
}
```

### Remote Streamable HTTP Mode with Least-Privilege Scoped Key
```json
{
  "mcpServers": {
    "proxy-guard": {
      "type": "streamable-http",
      "url": "https://gateway.example.com/mcp/proxy-guard",
      "headers": {
        "Authorization": "Bearer <GW_MCP_KEY_PROXY_GUARD>"
      }
    }
  }
}
```

---

## Core Configuration Reference

Toolcase Gateway strictly enforces Clean Architecture separation: **`.env` is reserved for database connection and server listener binding**, while all operational proxy settings, upstream targets, fallback chains, provider accounts, and modules are configured via the **Web Dashboard** and persisted in the encrypted **database repository** (SQLite).

### 1. Server Listener & Database Bootstrap (`.env`)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `DATABASE_URL` | `sqlite://.gw_state/gateway.db` | Database connection URL. Supports embedded SQLite, PostgreSQL, or MySQL. |
| `GW_STATE_DIR` | `.gw_state` | Directory for runtime state, local SQLite database, and installed modules. |
| `GW_ENCRYPTION_KEY` | *(empty)* | Master key for AES-256-GCM credential envelope encryption at rest (`openssl rand -hex 32`). |
| `GW_LISTEN_HOST` | `127.0.0.1` | Loopback bind address. Non-loopback IPs trigger security warnings. |
| `GW_LISTEN_PORT` | `28130` | Gateway HTTP listen port. |
| `GW_MAX_CONNECTIONS` | `256` | Maximum concurrent connection limit; excess rejected with `503`. |
| `GW_IO_TIMEOUT_SECS` | `120` | Read and write socket timeout in seconds (`0` disables). |

### 2. Operational Settings (Configured at `/dashboard` & Persisted in Database)

| Setting | Managed In | Description |
| :--- | :--- | :--- |
| **Upstream Target & Port** | Dashboard UI | Upstream OpenAI-compatible host and port (default: `127.0.0.1:20128`). |
| **Fallback Models** | Dashboard UI | Comma-separated candidate models for automatic failover cascades. |
| **Default Model** | Dashboard UI | Default model substituted when requests omit or specify an unknown model. |
| **Jev AI Accounts** | Dashboard UI | Jev decision API keys with automatic round-robin rotation and cooldowns. |
| **OpenRouter Credentials** | Dashboard UI | OpenRouter API keys and cookies for decision fallback cascades. |
| **Muse AI Credentials** | Dashboard UI | Confidential VM credentials, WebSocket notary tokens, and auto-approval modes. |
| **Addons & Modules** | Dashboard UI | Enable, order, and configure custom or external provider modules. |

*(Note: Bootstrap environment variables such as `GW_TARGET_HOST` or `GW_FALLBACK_MODELS` may still be supplied as initial seed defaults, but active values configured in the Dashboard UI and saved to the database take precedence).*

See [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md) for full configuration details and advanced tuning options.

---

## Extensible Modules & Addons (Optional Feature)

Modules are an optional feature for developers who want to extend Toolcase Gateway with bespoke external tools, proprietary models, or specialized provider adapters:

- **Isolated Execution**: Adapters run out-of-process using `stdio-stream` (newline-delimited JSON-RPC) or loopback HTTP.
- **Dedicated Namespace**: Each module claims an isolated prefix such as `/custom/<module-id>/*`.
- **Auto-Discovery**: Modules dropped into `./addons/<module-id>/` containing a `module.json` manifest are automatically registered on gateway boot.

A starter reference template is included in [`addons/echo-provider/`](addons/echo-provider/). For complete instructions on authoring or installing addons, see [`docs/MODULES.md`](docs/MODULES.md) and [`addons/README.md`](addons/README.md).

---

## Security Invariants

- **Loopback Enforcement**: Designed strictly to run locally adjacent to clients.
- **Zero Secret Commits**: Passwords, API tokens, and cookies are masked in logs and API output.
- **Memory & Process Safety**: Subprocess environments are sanitized; gateway master keys are never passed down.
- **Request Hygiene**: Strict HTTP parsing rejects ambiguous framing and CRLF header injections immediately.

For full architectural threat modeling, consult [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md).

---

## Development & Verification

```bash
cargo test                    # Run comprehensive unit and integration test suite
cargo clippy --all-targets    # Run static analysis and lint checks
cargo fmt -- --check          # Check code formatting compliance
cargo build --release         # Build optimized production binary
```

---

## Documentation Directory

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Architectural overview, canonical routes, and system lifecycle
- [`docs/SYSTEM_DESIGN.md`](docs/SYSTEM_DESIGN.md) — Core subsystems, zero-async mechanics, and file size governance
- [`docs/PROJECT_STRUCTURE.md`](docs/PROJECT_STRUCTURE.md) — Live source code directory tree and Clean Architecture layers
- [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md) — Configuration reference, database storage, and dashboard usage
- [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md) — Threat modeling, credential masking, and POSIX permissions
- [`docs/JEV_INTEGRATION.md`](docs/JEV_INTEGRATION.md) — Jev Decision API schemas and pool rotation mechanics
- [`docs/MODULES.md`](docs/MODULES.md) — Modular addon plugin guide, manifest schema, and auto-discovery

---

## License

MIT License — see [`LICENSE`](LICENSE).
