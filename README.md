<div align="center">

# Awaken Agents

**The open-source, self-hosted Managed Agents runtime — built in Rust.**

*Keep your existing AI SDKs. Point `baseURL` at one binary for crash-safe Sessions, hard tool approvals, and isolated sandboxes.*

**Backend:** `Anthropic Managed Agents` (Python · TS · Go · Java) · **Frontend:** `Vercel AI SDK` · `AG-UI / CopilotKit` · **Tools & CLIs:** `MCP` · `A2A` · `ACP` (`Claude Code` · `Codex`)

[![Release](https://img.shields.io/github/v/release/awakenworks/awaken?display_name=tag&color=0d9488)](https://github.com/awakenworks/awaken/releases)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-forbid(unsafe__code)-orange.svg)](formal/README.md)
[![Helm OCI](https://img.shields.io/badge/helm-oci%3A%2F%2Fghcr.io%2Fawakenworks%2Fcharts%2Fawaken-0f1689.svg)](deploy/charts/awaken/README.md)

**English** · [简体中文](README.zh-CN.md)

[Quickstart](#try-awaken) · [Why Awaken](#why-awaken) · [Scenarios](#deployment--usage-scenarios) · [Embed Rust SDK](#embed-the-rust-sdk) · [Examples](#build-with-awaken) · [Docs](docs/README.md) · [llms.txt](https://awakenworks.com/llms.txt)

</div>

<p align="center">
  <img src="docs/assets/console-hero.png" alt="Awaken Agents embedded Console pausing a durable Session at a hard runtime write approval gate with read-only input file isolation" width="100%" />
</p>

```diff
- client = Anthropic()                                  # crash = lost state · unguarded tools · no sandbox
+ client = Anthropic(base_url="http://127.0.0.1:8080")  # durable log · HITL approvals · bwrap/Container/K8s sandbox
```

> **One Agent, one durable Session, every standard protocol.** Start a Session from your backend, stream it live in React, enforce hard tool approvals, and survive refreshes or crashes — all from one zero-Node.js Rust binary scaling from laptop SQLite to split Kubernetes.

---

## Try Awaken

Tagged releases publish SHA-256 verified binaries (Linux / macOS / Windows), Cosign-signed GHCR images, and an official OCI Helm chart ([artifact & verification matrix](deploy/README.md#release-artifacts)).

### 1. Boot the runtime (under 30 seconds)

```sh
# Fastest: Docker (with persistent data volume)
docker run --rm -p 8080:8080 -v awaken-data:/var/lib/awaken ghcr.io/awakenworks/awaken:v1.0.1
```

```sh
# Or single binary — Linux / macOS (set AWAKEN_RELEASE_BASE_URL for a mirror)
curl -fsSL https://github.com/awakenworks/awaken/releases/download/v1.0.1/install.sh -o install.sh
sh install.sh v1.0.1
awaken --no-browser
```

<details>
<summary>Windows PowerShell · Docker Compose · Kubernetes Helm · Build from source</summary>

**Windows (PowerShell)** (pass `-ReleaseBaseUrl` for a mirror):
```powershell
Invoke-WebRequest https://github.com/awakenworks/awaken/releases/download/v1.0.1/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v1.0.1
awaken --no-browser
```

**Docker Compose** / **Kubernetes Helm** (`all-in-one` or `split`, see [chart docs](deploy/charts/awaken/README.md)):
```sh
docker compose -f deploy/compose.yaml up -d
# or on Kubernetes:
helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version 1.0.1 --namespace awaken --create-namespace
```

**Build from source** (Rust from [rust-toolchain.toml](rust-toolchain.toml), Node.js 22+, pnpm from [package.json](package.json)):
```sh
pnpm install --frozen-lockfile
cargo build --locked -p awaken-cli --bin awaken -p awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand
./target/debug/awaken --no-browser
```

- First start initializes `~/.awaken` with embedded IAM and prints a one-time Setup token (BYOK — no cloud account required; unset ambient model API-key env vars and configure keys in Console).
- The binary embeds the full Console (no Node.js at runtime). Use `--port` / `--data-dir` to customize; Linux Namespace isolation uses `bwrap` ([execution tiers](deploy/README.md#local-execution-tiers)).
- For explicit loopback no-login demos, use [examples/application/awaken.toml](examples/application/awaken.toml).

</details>

### 2. Run your first durable Session (no repo clone required)

Open <http://127.0.0.1:8080>, paste the printed Setup token, connect any model (**Anthropic, OpenAI, Gemini, DeepSeek, Kimi, OpenRouter**, or local **ACP**), publish the starter Agent in **Quickstart**, and call it straight from your app:

```python
# pip install anthropic
import os
from anthropic import Anthropic

client = Anthropic(
    base_url="http://127.0.0.1:8080",
    api_key=os.environ["AWAKEN_API_KEY"],
    max_retries=0,
)
scope = {"betas": ["managed-agents-2026-04-01"]}

session = client.beta.sessions.create(
    agent=os.environ["AWAKEN_AGENT_ID"],
    environment_id=os.environ["AWAKEN_ENVIRONMENT_ID"],
    title="Release check",
    **scope,
)
client.beta.sessions.events.send(
    session.id,
    events=[{"type": "user.message", "content": [{"type": "text", "text": "Give me a two-item API review checklist."}]}],
    **scope,
)
print(f"Live Console (refresh or restart safe): http://127.0.0.1:8080/w/default/sessions/{session.id}")
```

Refresh the browser, `kill -9` the server, or continue the **exact same `session.id`** from a React frontend over **Vercel AI SDK** (`POST /v1/ai-sdk/chat`) or **AG-UI** (`POST /v1/ag-ui`) — committed events, pending approvals, and artifacts stay intact.

<!-- managed-example:start -->
<details>
<summary>View the exact runnable backend example</summary>

This entry is shared with Console. Run it using the commands above; keep
[its support file](examples/application/support.mjs) beside it when copying.

```js
// npm install @anthropic-ai/sdk
// Trusted backend example. Keep the service API key out of browser code.
import Anthropic from '@anthropic-ai/sdk';
// Run inside examples/application; support.mjs handles CLI options and observation.
import { readCommand, openManagedSession, managedConsolePath, observe } from './support.mjs';

try {
  const { values, positionals, timeoutMs } = readCommand();
  const baseURL = process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080';
  const serviceKey = process.env.AWAKEN_API_KEY ?? 'local';
  const { client, session, scope } = await openManagedSession(Anthropic, {
    sessionId: values.session,
    agent: process.env.AWAKEN_AGENT_ID,
    environmentId: process.env.AWAKEN_ENVIRONMENT_ID,
    workspaceId: process.env.AWAKEN_WORKSPACE_ID,
    title: process.env.AWAKEN_SESSION_TITLE,
    apiKey: serviceKey, baseURL,
    timeoutMs,
  });
  console.log(`session=${session.id}`);
  console.log(`Open in Console: ${new URL(managedConsolePath(session.id, process.env.AWAKEN_WORKSPACE_ID), baseURL).href}`);

  if (values.history) {
    for await (const event of client.beta.sessions.events.list(session.id, scope)) {
      if (event.processed_at && event.type === 'agent.message') {
        for (const block of event.content ?? []) if (block.type === 'text') console.log(block.text);
      }
    }
  } else {
    const event = values.approve || values.deny
      ? { type: 'user.tool_confirmation', tool_use_id: values.approve ?? values.deny, result: values.approve ? 'allow' : 'deny' }
      : { type: 'user.message', content: [{ type: 'text', text: positionals.join(' ') || 'Reply with a two-item API review checklist.' }] };
    const receiptId = values.receipt ?? (await client.beta.sessions.events.send(session.id, {
      events: [event], ...scope,
    })).data[0]?.id;
    if (!receiptId) throw new Error('The server returned no Event receipt; inspect the Session before submitting again');
    console.log(`receipt=${receiptId}`);

    await observe(client, session.id, receiptId, scope, timeoutMs);
  }
} catch (error) {
  console.error(`Example failed: ${error.status ? `HTTP ${error.status}; ` : ''}${error.message}`);
  process.exitCode = 1;
}
```
</details>
<!-- managed-example:end -->

---

## Why Awaken

Most AI demos take an afternoon. Taking them to production breaks on the same four failure modes — **crashes wipe state, tools run unguarded, code executes in your app process, and backend/UI/CLI histories drift apart.**

Awaken is not another prompt framework to rewrite your app into. It is the **durable execution and governance runtime underneath your existing stack**:

| Production requirement | Plain LLM SDKs | In-process agent frameworks | **Awaken Agents** |
|---|---|---|---|
| **Crash & refresh recovery** | Roll your own DB & replay | Tied to one app process | **Durable commit log + claim-fenced failover** |
| **Tool safety & approvals** | Prompt instructions | Custom callback plumbing | **Hard runtime HITL approvals + YAML tool state machines** |
| **Code & file isolation** | Runs inside your server | External sandbox add-on | **Built-in `bwrap` / Container / hardened K8s Pods (DB-free Workers)** |
| **Backend + UI + CLI unity** | Separate state per client | Locked to one language | **One Session across Managed Agents, AI SDK, AG-UI, MCP, A2A & ACP** |

### Hard runtime control — not prompt hope

Enforce tool ordering and human approval in the Rust kernel with declarative YAML [tool state machines](docs/design/tool-state-machine.md). If the model tries to skip a check, the runtime blocks it before execution:

```yaml
machines:
  - name: read-before-write
    scope: thread
    key: "{file_path}"
    initial: unread
    transitions:
      - on: 'read(file_path ~ "*")'
        from: [unread, read, written]
        to: read
      - on: 'write(file_path ~ "/mnt/session/outputs/*")'
        from: [read, written]
        to: written
        on_violation: { action: deny, reason: "Read {file_path} before writing." }
```

### One Rust binary locally, zero-DB Workers on Kubernetes

```mermaid
flowchart LR
  App["Any Stack<br/>Python · TS · Go · Java · React"]
  Proto["Standard Protocols<br/>Managed Agents · AI SDK · AG-UI · MCP · A2A"]
  Awaken["Awaken Runtime (Rust)<br/>AllInOne binary or K8s split<br/>Control · Coordinator · DB-free Workers"]
  Models["Models & Local CLIs<br/>Anthropic · OpenAI · Gemini · DeepSeek · Kimi · ACP"]
  Exec["Isolated Execution<br/>MCP · Built-in Hands · bwrap / Container / K8s Pods"]

  App --> Proto --> Awaken
  Awaken --> Models
  Awaken --> Exec
```

- **Govern your local coding CLIs too:** Route Agents to workstation `acp:claude` or `acp:codex` via [local host ACP](deploy/README.md#local-host-acp-on-a-split-worker) — local CLI logins stay on the workstation while Control keeps audit logs, policies, and approvals.
- **Built for security review:** Workspace-wide `unsafe_code = "forbid"`, [Kani formal proofs & bounded TLA+ models](formal/README.md), AEAD credential envelopes, cloud-IMDS-blocking K8s `NetworkPolicy`, GDPR erasure fencing, and Cosign OIDC-signed releases.

> **Honest scope:** Recovery follows committed facts and configured policy — reconcile uncertain external side effects before retrying, and note that budget admission does not hard-cap every task cost. A short prompt or trusted one-off script needs less infrastructure.

---

## Build with Awaken

Explore working reference apps and end-to-end guides in [examples/](examples/README.md):

| What you want to build | Working example |
|---|---|
| **Refresh-safe React chat** | [Browser application](examples/application/README.md#browser-use-the-same-history-through-ai-sdk) — short-lived `aat_*` token + Vercel AI SDK / AG-UI over the backend's Session |
| **Coding agent with human approvals** | [Coding TUI](crates/sdk/devtools/awaken-runtime-examples/examples/coding_agent/README.md) or Console's Repository change starter |
| **Full multi-agent reference apps** | [Cowork, Design & DeepSeek Harness](examples/README.md#full-reference-applications) |
| **In-process Rust agent (no daemon)** | [Independent SDK consumer](examples/sdk-consumer/README.md) |

## Embed the Rust SDK

Building a Rust CLI, TUI, desktop app, or service without a separate daemon? Link `awaken-runtime` directly:

```rust
use std::sync::Arc;
use awaken_runtime::{ExecutableAgentSnapshot, ModelBinding, Runtime, RuntimeRunContext};
use awaken_store_inmem::MemoryCommitCoordinator;

let clock = awaken_time::system_clock();
let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
let runtime = Runtime::new().with_clock(clock).with_llm(Arc::new(my_llm));
let agent = ExecutableAgentSnapshot::builder("assistant")
    .instructions("Answer from cited sources.")
    .model(ModelBinding::parse("demo", "stub", "stub")?)
    .build();

let conversation = runtime.conversation(&agent, "conversation", RuntimeRunContext::new().with_store(store))?;
let outcome = conversation.run("Summarize the release notes.").await?;
```

See the [Rust SDK guide](crates/sdk/runtime/awaken-runtime/README.md) and [offline SDK examples](examples/sdk-consumer/README.md). *(Standalone crates.io publishing follows stabilization of pre-release git dependencies; consume via workspace or pinned git rev for now.)*

## Deployment & usage scenarios

<details>
<summary>Expand full deployment topology matrix & capability reference</summary>

| Scenario | Deployment | How you connect | Key boundary |
|---|---|---|---|
| **Local dev & evaluation** | Single binary (`awaken`) or Docker Compose | Publish in Console (`:8080`); call **Managed Agents** from any language | Embedded IAM; Linux `bwrap` Namespace (host-backed Local on macOS/Windows) |
| **Small team / single VM** | Hardened `awaken all-in-one` + TLS | Backends use **Managed Agents**; web chat mints short-lived tokens for **AI SDK / AG-UI** | Persistent `data_dir` & `control-seal.key`; explicit `ai_sdk_browser_origins` |
| **Enterprise cloud-native** | Kubernetes Helm (`topology=split`) + PostgreSQL (+ optional NATS) | Same **Managed Agents / AI SDK / AG-UI / A2A / MCP** APIs + schedules, webhooks, OTel | Public/internal port split + `NetworkPolicy`; Vault CSI; hardened K8s Sandbox Pods |
| **Hybrid workstation (ACP)** | Central Control/Coordinator + workstation `awaken-worker` | Route Agents to local `acp:codex` / `acp:claude` ([local host ACP](deploy/README.md#local-host-acp-on-a-split-worker)) | Local CLI logins never leave the workstation |
| **In-process Rust app** | Link `awaken-runtime` crate (no daemon) | Embed Runtime loop, typed tools, approvals, and store directly | Host binary owns process, storage, and IO |

**Full capability surface:**
- **Workflow & runtime:** [Tool state machines](docs/design/tool-state-machine.md), Goal/Outcome grading, sub-Agent delegation, background tasks, context compaction, [Session budgets](crates/platform/session/awaken-session-contract/src/budget.rs), [runtime extensions](docs/design/runtime-behavior.md#runtime-extension-surface).
- **Memory & resources:** BLAKE3 content-addressed Files, Repositories, versioned MemoryStores, Skills, [Linux FUSE write-through mounts](crates/platform/sandbox/awaken-sandbox-memoryd/src/lib.rs), [**Managed Dream**](docs/design/managed-dream.md) offline memory distillation ([resources guide](docs/design/resources-memory-files-skills.md)).
- **Models & automation:** OpenAI / Anthropic / Gemini dialects (7 built-in presets incl. DeepSeek & Kimi — [model catalog](crates/platform/config/awaken-model-catalog/src/lib.rs)), [scheduled Deployments & SSRF-guarded Webhooks](docs/design/managed-deployments.md#recovery-and-webhooks).
- **Security & observability:** Multi-tenant IAM, [Vault & AEAD envelopes](docs/design/credentials-and-vaults.md), [application auth](docs/application-authentication.md), GDPR erasure fencing, [OpenTelemetry + PII redaction](crates/sdk/support/awaken-observability/src/lib.rs), [formal verification](formal/README.md).

</details>

---

## Using an AI coding agent to integrate Awaken?

Point Claude Code, Codex, Cursor, or Antigravity at [`https://awakenworks.com/llms.txt`](https://awakenworks.com/llms.txt) (or [AGENTS.md](AGENTS.md), [OpenAPI](contracts/openapi.generated.json), [Managed Agents coverage](contracts/anthropic-managed/operation-coverage.generated.json), and [Helm values](deploy/charts/awaken/values.yaml)) — `< 20 KB` of machine-readable contracts so your coding agent can wire up Awaken without reading source code.

## Community, contributing & license

- **Docs & learning:** [Documentation](docs/README.md) · [Changelog](CHANGELOG.md) · [Self-hosting](deploy/README.md) · [Companion books & fault labs](https://awakenworks.com/book)
- **Contribute:** Single-crate local checks are enough to open a Draft PR (maintainers help with Kani/TLA+ proofs and heavy CI). Start with [CONTRIBUTING.md](CONTRIBUTING.md#quick-start-for-external-contributors) and browse [`good first issue`](https://github.com/awakenworks/awaken/labels/good%20first%20issue) or [`help wanted`](https://github.com/awakenworks/awaken/labels/help%20wanted). Examples and README projections stay verified via `pnpm examples:check`.
- **Support:** Open a [GitHub Issue](https://github.com/awakenworks/awaken/issues) for bugs or integration proposals; for enterprise deployment support, visit [AwakenWorks](https://awakenworks.com/enterprise?product=agents#apply).
- **License:** [Apache-2.0](LICENSE) (consult individual package or file metadata for adopted code).
