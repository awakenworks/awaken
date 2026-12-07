# Awaken Agents

**English** | [简体中文](README.zh-CN.md)

**Self-hosted, cloud-native AI agent runtime — built in Rust, usable from any stack.**

Publish an Agent once and share **one durable Session** across **Managed Agents** (Python / TypeScript / Go / Java backends), **Vercel AI SDK & AG-UI** (React / Next.js / CopilotKit frontends), **MCP** (tools in any language), and **A2A / ACP** (multi-agent & coding harnesses) — or embed `awaken-runtime` directly inside a Rust process. All with crash recovery, human-in-the-loop tool approvals, declarative workflow rules, and isolated sandboxes.

[Quickstart](#try-awaken) · [Scenarios](#deployment--usage-scenarios) · [Embed Rust SDK](#embed-the-rust-sdk) · [Self-Hosting & Helm](deploy/README.md) · [Examples](examples/README.md) · [Docs](docs/README.md) · [llms.txt](https://awakenworks.com/llms.txt)

```mermaid
flowchart LR
  App["Your App (Any Language)<br/>Python · TypeScript · Go · Java · React"]
  Proto["Standard Protocols<br/>Managed Agents · AI SDK · AG-UI · A2A · MCP"]
  Awaken["Awaken Platform (Rust)<br/>Single binary AllInOne or K8s split<br/>Control · Coordinator · DB-free Workers"]
  Models["Models & Harnesses<br/>Anthropic · OpenAI · Gemini · DeepSeek · Kimi · ACP"]
  Exec["Tools & Sandboxes<br/>MCP · Built-in Hands · bwrap / Container / K8s Pods"]

  App --> Proto --> Awaken
  Awaken --> Models
  Awaken --> Exec
```

## Why Awaken

- **One Agent, one durable Session, every standard protocol.** Ships as a single Rust binary (no Rust or Node.js runtime needed). Backends call **Managed Agents** (`anthropic` Python, `@anthropic-ai/sdk` TS, Go, Java), web & copilot UIs stream via **Vercel AI SDK** or **AG-UI** over the **exact same Session history**, custom tools plug in via **MCP**, and remote Agents / local CLIs connect via **A2A / ACP**.
- **Durable Sessions & crash recovery.** Session state, approvals, and sub-Agent delegations commit to a durable log — reconnects, browser refreshes, and restarts resume the same work under your recovery policy.
- **Hard runtime control, not prompt hope.** Enforce tool permissions (allow / deny / pause for human approval), declarative JSON/YAML [tool state machines](docs/design/tool-state-machine.md), and Goal/Outcome grading.
- **Local-first, cloud-native ready.** Start in seconds with one binary and SQLite (Linux `bwrap` Namespace isolation; host-backed Local on macOS/Windows, with Container/K8s sandboxes for isolated workloads); scale out on Kubernetes via the official Helm chart with split Control / Coordinator / **database-free Workers**, hardened per-Session Sandbox Pods (`kube` API), Vault CSI, and OpenTelemetry.
- **High-trust engineering.** Workspace-wide `unsafe_code = "forbid"`, [Kani formal proofs & bounded TLA+ models](formal/README.md), AEAD credential envelopes, SSRF-guarded webhooks, and Cosign OIDC-signed releases.

## Deployment & usage scenarios

| Scenario | Deployment | How you connect & use | Key boundary |
|---|---|---|---|
| **Local dev & evaluation** | Single binary (`awaken`) or Docker Compose | Publish in Console (`:8080`); call **Managed Agents** from Python / TS / Go / Java | Embedded IAM; Linux `bwrap` Namespace (host-backed Local on macOS/Windows) |
| **Small team / single VM** | Hardened single-node `awaken all-in-one` + TLS | Backends use **Managed Agents**; web chat mints short-lived tokens for **AI SDK / AG-UI** | Persistent `data_dir` & `control-seal.key`; explicit `ai_sdk_browser_origins`; Namespace/Container sandbox |
| **Enterprise cloud-native** | Kubernetes Helm (`topology=split`) + PostgreSQL (+ optional NATS) | Same **Managed Agents / AI SDK / AG-UI / A2A / MCP** APIs + schedules, webhooks, OTel | Public/internal port split + `NetworkPolicy`; K8s Secret / Vault CSI; hardened K8s Sandbox Pods |
| **High-risk tools & approvals** | Any topology with Namespace, Container, or K8s Sandbox | Combine **HITL approvals**, [tool state machines](docs/design/tool-state-machine.md), and **MCP** tools in any language | Never use `sandbox_tier = "local"` for shared or untrusted workloads |
| **Hybrid workstation (local CLI)** | Central Control/Coordinator + workstation `awaken-worker` | Route Agents to local `acp:codex` / `acp:claude` via [local host ACP](deploy/README.md#local-host-acp-on-a-split-worker) | Local CLI logins stay on the workstation; never uploaded to Control |
| **In-process Rust app** | No daemon; link `awaken-runtime` crate | Embed Runtime loop, typed tools, approvals, and store directly in Rust | Host binary owns process, storage, and IO |

## Try Awaken

Tagged releases publish checksum-verified binaries (Linux/macOS/Windows), Cosign-signed GHCR images, and an official OCI Helm chart ([full artifact & verification matrix](deploy/README.md#release-artifacts)).

**Linux / macOS** (set `AWAKEN_RELEASE_BASE_URL` to use a regional/internal mirror):

```sh
curl -fsSL https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.sh -o install.sh
sh install.sh v1.0.0
awaken --no-browser
```

**Windows (PowerShell)** (pass `-ReleaseBaseUrl` for a mirror):

```powershell
Invoke-WebRequest https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v1.0.0
awaken --no-browser
```

**Docker Compose** (local evaluation) / **Kubernetes Helm** (`all-in-one` or `split`, see [chart docs](deploy/charts/awaken/README.md)):

```sh
docker compose -f deploy/compose.yaml up -d
# or on Kubernetes:
helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version 1.0.0 --namespace awaken --create-namespace
```

<details>
<summary>Build from source & local startup notes</summary>

Requires Rust from [rust-toolchain.toml](rust-toolchain.toml), Node.js 22+, and pnpm from [package.json](package.json):

```sh
pnpm install --frozen-lockfile
cargo build --locked -p awaken-cli --bin awaken -p awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand
./target/debug/awaken --no-browser
```

- First start initializes `~/.awaken` with embedded IAM and prints a one-time Setup token (BYOK — no cloud account required; unset ambient model API-key env vars for the server process and configure keys in Console).
- The binary embeds the full Console (no Node.js at runtime). Use `--port` / `--data-dir` to customize; Linux Namespace execution requires `bwrap` ([execution tiers](deploy/README.md#local-execution-tiers)).
- For explicit loopback no-login demos, use [examples/application/awaken.toml](examples/application/awaken.toml).

</details>

### Connect your first Agent (any stack, shared Session)

1. Open <http://127.0.0.1:8080>, enter the printed Setup token, and connect a provider under **Models & credentials** (built-in presets: **Anthropic, OpenAI, OpenRouter, Google AI Studio, Vertex AI, DeepSeek, Kimi**, or supported ACP runtimes).
2. In **Quickstart**, publish **Task assistant**, copy its **Agent ID** and **Environment ID** from **Integrate**, and create a Workspace service API key under **Access**.
3. Pick the protocol that matches your stack — all of them project the **same published Agent and durable Session history**:

| Surface | Protocol / SDK | Endpoint / binding |
|---|---|---|
| **Backends (Python / TS / Go / Java)** | **Managed Agents** (official Anthropic SDKs or HTTP) | `/v1/agents`, `/v1/sessions` |
| **Web & Copilot UIs (React / Next.js / CopilotKit)** | **Vercel AI SDK** · **AG-UI** (short-lived token from backend) | `POST /v1/ai-sdk/chat` · `POST /v1/ag-ui` (+ `/threads/{id}/messages`) |
| **Tools (any language)** | **MCP** (outbound tool servers & scoped inbound export) | Agent `mcp_servers` · `/v1/mcp` |
| **Multi-agent & coding CLIs** | **A2A** · **ACP** (`codex`, `claude`, etc.) | `/v1/a2a`, `/.well-known/agent-card.json` · ACP runtime binding |

Run the backend example (Managed Agents), then optionally start the React chat frontend (Vercel AI SDK) against the same `AWAKEN_SESSION_ID` ([application guide](examples/application/README.md)):

```sh
export AWAKEN_AGENT_ID=your-published-agent-id
export AWAKEN_ENVIRONMENT_ID=your-environment-id
export AWAKEN_API_KEY=your-workspace-service-api-key
pnpm --filter @awaken/application-example managed -- "Reply with a two-item API review checklist."
```

See the [application guide](examples/application/README.md) for follow-up turns, history readback, tool approvals, timeout recovery, and continuing the same Session in a React UI over Vercel AI SDK (or AG-UI / CopilotKit).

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

## Embed the Rust SDK

For Rust CLIs, TUIs, desktop apps, or services that do not want a separate daemon, embed `awaken-runtime` directly:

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

See [Rust SDK guide](crates/sdk/runtime/awaken-runtime/README.md) and [offline SDK examples](examples/sdk-consumer/README.md). (Standalone crates.io publishing follows stabilization of pre-release git dependencies; consume via workspace or pinned git rev for now.)

## Build with Awaken

| Next task | Example / guide |
|---|---|
| React chat with refresh-safe history | [Browser application](examples/application/README.md#browser-use-the-same-history-through-ai-sdk) (short-lived token + Vercel AI SDK) |
| Repository edits with human approvals | [Coding TUI](crates/sdk/devtools/awaken-runtime-examples/examples/coding_agent/README.md) or Console's Repository change starter |
| Sourced research brief with Files / MCP | Console's Evidence brief starter |
| Embedded Rust execution | [Independent SDK consumer](examples/sdk-consumer/README.md) |
| Complete reference applications | [Cowork, Design & DeepSeek Harness](examples/README.md#full-reference-applications) |

## Capabilities & boundaries

| Area | Highlights | Docs |
|---|---|---|
| **Workflow & runtime** | Declarative tool state machines, Goal/Outcome grading, sub-Agent delegation, background tasks, context compaction, Session budgets | [Tool state machines](docs/design/tool-state-machine.md) · [Extensions](docs/design/runtime-behavior.md#runtime-extension-surface) · [Budgets](crates/platform/session/awaken-session-contract/src/budget.rs) |
| **Memory & resources** | BLAKE3 content-addressed Files, Repositories, versioned MemoryStores, Skills, Linux FUSE write-through MemoryStore mounts, **Managed Dream** (offline memory distillation) | [Resources](docs/design/resources-memory-files-skills.md) · [Managed Dream](docs/design/managed-dream.md) · [FUSE](crates/platform/sandbox/awaken-sandbox-memoryd/src/lib.rs) |
| **Models & automation** | OpenAI / Anthropic / Gemini dialects (7 built-in presets incl. DeepSeek & Kimi), scheduled Deployments, SSRF-guarded Webhooks | [Models](crates/platform/config/awaken-model-catalog/src/lib.rs) · [Deployments & webhooks](docs/design/managed-deployments.md#recovery-and-webhooks) |
| **Security & cloud-native** | Multi-tenant IAM, Vault & AEAD credential envelopes, DB-free Workers, hardened K8s Sandbox Pods (`NetworkPolicy`, reverse-dial, `ownerReference` GC), GDPR erasure, OpenTelemetry + PII redaction | [Credentials & vaults](docs/design/credentials-and-vaults.md) · [Authentication](docs/application-authentication.md) · [Observability](crates/sdk/support/awaken-observability/src/lib.rs) |
| **Verification** | `unsafe_code = "forbid"`, Kani production-kernel proofs, bounded TLA+ models, Cosign-signed images & `verification.json` manifests | [Formal verification](formal/README.md) · [Release artifacts](deploy/README.md#release-artifacts) |

> **Honest scope:** Recovery follows committed facts and configured policy — reconcile uncertain external side effects before retrying, and note that budget admission does not hard-cap every task cost. A short prompt or trusted one-off script may need less infrastructure.

## Docs, AI agent index & license

- **Guides & specs:** [Documentation](docs/README.md) · [Self-hosting](deploy/README.md) · [Contributing](CONTRIBUTING.md) · [Examples and validation](examples/README.md) · [Companion books & fault labs](https://awakenworks.com/book)
- **Contribute:** Start with the [external contributor quick start](CONTRIBUTING.md#quick-start-for-external-contributors) and browse [`good first issue`](https://github.com/awakenworks/awaken/labels/good%20first%20issue) or [`help wanted`](https://github.com/awakenworks/awaken/labels/help%20wanted) — single-crate local checks are enough to open a Draft PR (maintainers help with TLA+/Kani proofs and heavy CI). Examples and README projections stay checked via `pnpm examples:check`.
- **For AI coding agents / LLMs:** [AGENTS.md](AGENTS.md) · [awakenworks.com/llms.txt](https://awakenworks.com/llms.txt) · [OpenAPI](contracts/openapi.generated.json) · [Managed Agents coverage](contracts/anthropic-managed/operation-coverage.generated.json) · [Helm values](deploy/charts/awaken/values.yaml)
- **Support:** For enterprise deployment or integration support, see [AwakenWorks](https://awakenworks.com/enterprise?product=agents#apply).
- **License:** [Apache-2.0](LICENSE) (consult individual package or file metadata for adopted code).
