# Awaken Agents

**Self-hosted durable AI agent platform & embedded Rust SDK.**

Run persistent, crash-recoverable AI Agents on your own infrastructure — with
immutable Agent publications, human-in-the-loop tool approvals, isolated
Sandboxes, and multi-protocol APIs — **or** embed the same Rust execution core
directly inside your own Rust process without a separate server daemon.

[Quickstart](#try-awaken) · [Embed Rust SDK](#embed-the-rust-sdk) ·
[Self-Hosting & Helm](deploy/README.md) · [Runnable Examples](examples/README.md) ·
[Documentation](docs/README.md) · [llms.txt](https://awakenworks.com/llms.txt)

## Why Awaken

- **Keep the same work across connections.** Inspect committed Session history
  after a reconnect or restart; eligible interrupted work follows its recovery policy.
- **Decide what tools may do.** Configure supported tools to allow, deny or wait
  for a human decision, then continue the same work.
- **Choose your application stack and execution.** Use Managed Agents, AI SDK,
  AG-UI, A2A or MCP interfaces, and select Native, supported ACP or remote A2A
  execution according to their documented capabilities.
- **One execution core, two adoption modes.** Start with the self-hosted platform
  (single binary, Docker Compose, or Kubernetes Helm chart) or embed `awaken-runtime`
  directly in Rust with identical commit, policy, and Skill semantics.

## Choose your integration path

| Path | Best when | What you deploy | What Awaken owns | Start here |
|---|---|---|---|---|
| **Self-Hosted Platform** | Building an AI product or internal platform in TypeScript, Python, Go, or Rust and wanting durable Sessions, Console UI, approvals, sandboxes, and multi-Worker scaling | Single binary (`awaken`), Docker Compose, or Kubernetes Helm chart (`oci://ghcr.io/awakenworks/charts/awaken`) | Agent publication, durable Sessions, Run ingress, Worker placement, Sandboxes, IAM/service keys, and protocol adapters | [Try Awaken](#try-awaken) · [Self-hosting guide](deploy/README.md) |
| **Embedded Rust SDK** | Building a Rust CLI, TUI, desktop app, or backend service that owns its own process, storage, and IO without running a separate platform daemon | Your own Rust binary linking `awaken-runtime` (zero extra daemon process) | Immutable `ExecutableAgentSnapshot`, Skill discovery, model/tool loop, permission/approval tickets, hooks, and atomic step commit | [Embed the Rust SDK](#embed-the-rust-sdk) · [SDK reference](crates/sdk/runtime/awaken-runtime/README.md) |

## Protocol & ecosystem compatibility

| Surface | Protocol / SDK | Primary use |
|---|---|---|
| Backend apps | **Managed Agents** (`@anthropic-ai/sdk` TS, `anthropic` Python) | Durable Sessions, resumable tool approvals, event replay |
| Web frontends | **Vercel AI SDK** / **AG-UI** (CopilotKit) | Streaming chat UI with shared durable Session history |
| Tool integration | **MCP** (Model Context Protocol) + built-in sandboxed Hands | Connect external tool servers or isolated local/remote file & shell tools |
| Agent-to-Agent | **A2A** (Agent2Agent) + **ACP** (Codex / Claude Code) | Delegate across remote Agents or run external ACP coding harnesses |

## Try Awaken

### Option A: Install the Self-Hosted Platform

Tagged releases publish checksum-verified archives (`awaken` + `awaken-sandbox`
companion, `README.md`, `LICENSE`, `deploy/compose.yaml`, `.sha256`, and
`.verification.json`) for Linux (`x86_64`), macOS (`arm64` / `x86_64`), and
Windows (`x86_64`), Cosign-signed container images on GHCR (`awaken`,
`awaken-control`, `awaken-coordinator`, `awaken-worker`, `awaken-sandbox`), and
the official OCI Helm chart (`oci://ghcr.io/awakenworks/charts/awaken`). See
[release artifacts and verification](deploy/README.md#release-artifacts) for the
complete matrix.

**Linux / macOS:**

```sh
curl -fsSL https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.sh -o install.sh
sh install.sh v1.0.0
awaken --no-browser
```

**Windows (PowerShell):**

```powershell
Invoke-WebRequest https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v1.0.0
awaken --no-browser
```

**Docker Compose (local evaluation):**

```sh
docker compose -f deploy/compose.yaml up -d
docker compose -f deploy/compose.yaml logs awaken
```

**Kubernetes (Helm chart — AllInOne or split Control + Coordinator + Worker):**

```sh
helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version 1.0.0 \
  --namespace awaken --create-namespace
```

See the [Helm chart reference](deploy/charts/awaken/README.md) for split
PostgreSQL + NATS production deployments.

### Option B: Build from source

Use this source checkout and its matching dependencies: Rust from
[rust-toolchain.toml](rust-toolchain.toml), Node.js 22+ and pnpm from
[package.json](package.json). Public packages can describe an older release
line; choose documentation matching the version you install.

From the repository root, build the matching binaries, then start the service:

```sh
pnpm install --frozen-lockfile
cargo build --locked -p awaken-cli --bin awaken -p awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand
./target/debug/awaken --no-browser
```

For a release-optimized binary, add `--release` and run `./target/release/awaken --no-browser`
(run `pnpm build` beforehand if you modified Console sources).

The first start initializes an empty local data directory and prints its path
and new Workspace ID. Later starts reuse that installation; it must not be
initialized or adopted again, and deleting the directory starts over with a new
installation. Once installed on your PATH, `awaken` starts the same mode.

Local startup uses embedded IAM and your provider access (BYOK); it requires no
Cloud account. Open the printed Console address, normally
<http://127.0.0.1:8080>, and enter the one-time Setup token from that terminal.
Without `--no-browser`, the opened browser consumes a single-use local
authorization handoff.

The server rejects exported API-key variables and names them in its startup
message. Unset those variables for the Awaken process and configure BYOK through
the Models form. Keep SDK service keys in the calling application's environment.

AllInOne starts the API, embedded Console and local Worker together, and keeps
local state under `~/.awaken`. Use `--port` for an occupied port or `--data-dir`
for a dedicated evaluation directory. The binary contains the complete Console
and needs no external web directory or Node.js at runtime. Linux Namespace
execution requires usable `bwrap`; other tiers and shared deployment are
covered by the [deployment guide](deploy/README.md#local-execution-tiers).

The supplied [application demo configuration](examples/application/awaken.toml)
explicitly selects loopback no-login mode and `target/application-data`; using
that configuration is an explicit choice rather than the startup default.

In **Models & credentials**, connect a model provider or supported ACP runtime.
Choose **Task assistant** in **Quickstart**, then review, publish and run it.
Copy the published Agent and Environment IDs from **Integrate**.

Create a dedicated Workspace service API key under **Access** and keep it in the backend terminal.
The browser IAM session is not an SDK credential. In another terminal at the
repository root:

```sh
export AWAKEN_AGENT_ID=your-published-agent-id
export AWAKEN_ENVIRONMENT_ID=your-environment-id
export AWAKEN_API_KEY=your-workspace-service-api-key
pnpm --filter @awaken/application-example managed -- "Reply with a two-item API review checklist."
```

You should see a Session ID, the exact accepted input receipt, the reply and
`status=end_turn`. The [application guide](examples/application/README.md)
shows a second message, history readback, approvals and timeout recovery.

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

If you are building a Rust CLI, desktop app, TUI, or backend service and do not
want a separate platform daemon, embed `awaken-runtime` directly in your process
with your own model, tools, and commit store:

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

See the [Rust SDK guide](crates/sdk/runtime/awaken-runtime/README.md) for typed
tools, async human-in-the-loop approvals, cancellation, and crash recovery, and
[independent SDK consumer](examples/sdk-consumer/README.md) for runnable offline
examples. Standalone crates.io publishing follows stabilization of external
pre-release git dependencies; consume via workspace or pinned git dependency in
the meantime.

## Build with Awaken

| Your next task | Existing example or guide |
|---|---|
| Add a React chat and refresh without losing history | [Browser application](examples/application/README.md#browser-use-the-same-history-through-ai-sdk): a small backend mints the existing short-lived token; the page uses AI SDK |
| Embed execution inside Rust | [Independent SDK consumer](examples/sdk-consumer/README.md): offline examples and executable tests for tools, streaming, approval and restart |
| Work on a repository with approved edits | [Coding TUI](crates/sdk/devtools/awaken-runtime-examples/examples/coding_agent/README.md), or the Console's Repository change starter with a filesystem-capable Environment |
| Produce a sourced research brief | Console's Evidence brief starter with supplied Files, configured search or MCP; inspect sources as well as the answer |
| Explore complete application boundaries | [Reference applications](examples/README.md#full-reference-applications), each with its own source and evidence level |

An Agent defines published behavior; an Environment declares execution needs.
A Session retains work and history, and a Run executes work within it. Backends
use Managed Agents; AI SDK and AG-UI connect application UIs; MCP connects tools;
A2A connects Agents. [Authentication](docs/application-authentication.md) and
[runtime capabilities](docs/design/acp-harness-capability-and-tool-bridge.md)
define their different boundaries.

## More capabilities

Bind [Files, repositories, MemoryStores and Skills](docs/design/resources-memory-files-skills.md),
run [scheduled tasks](docs/design/managed-deployments.md), receive
[lifecycle webhooks](docs/design/managed-deployments.md#recovery-and-webhooks),
and inspect usage with [Session budgets](crates/platform/session/awaken-session-contract/src/budget.rs).
The Runtime also supports [extensions](docs/design/runtime-behavior.md#runtime-extension-surface),
Native [tool state machines](docs/design/tool-state-machine.md) and sub-Agent delegation.

Recovery follows committed facts and configured policy. Reconcile uncertain
external outcomes before retrying; budget admission does not cap every task
cost. Runtime, provider and Environment determine which features are available.
A short prompt or trusted one-off script may need less infrastructure.

## Conceptual Guide & Interactive Labs

To study the first principles behind agent loops, tool governance, crash
recovery, distributed leases, and application design, read the companion books
(*Agent Engineering* and *Agent Applications*) and try the interactive fault
labs at [awakenworks.com/book](https://awakenworks.com/book) (source on
[GitHub](https://github.com/awakenworks/agent-systems-book)). These materials
are non-normative; this repository remains the sole normative specification.

## For AI coding agents & LLMs

Machine-readable specifications, repository rules, and docs indexes for coding
agents (Claude Code, Codex, Cursor, Windsurf, Copilot):

| Resource | Path / URL | Use for |
|---|---|---|
| Agent & validation rules | [AGENTS.md](AGENTS.md) | Platform validation rules and repository workflow constraints |
| Documentation site index | [awakenworks.com/llms.txt](https://awakenworks.com/llms.txt) · [docs/llms.txt](https://awakenworks.com/docs/llms.txt) | Compact LLM-ready sitemap of platform and embedded SDK docs |
| Management & protocol OpenAPI | [contracts/openapi.generated.json](contracts/openapi.generated.json) | Exact HTTP routes, request/response schemas, and error shapes |
| Managed Agents coverage | [contracts/anthropic-managed/operation-coverage.generated.json](contracts/anthropic-managed/operation-coverage.generated.json) | Supported Managed Agents API operations and SDK compatibility |
| Model & provider schemas | [contracts/model-schemas.generated.json](contracts/model-schemas.generated.json) | Valid provider, model binding, and capability fields |
| Helm deployment values | [deploy/charts/awaken/values.yaml](deploy/charts/awaken/values.yaml) | All Kubernetes AllInOne and split Control/Coordinator/Worker knobs |
| Architecture & invariants | [docs/README.md](docs/README.md) · [docs/INVARIANTS.md](docs/INVARIANTS.md) | Bounded contexts, ADRs, and mechanical guardrails |

## Documentation and contribution

[Documentation](docs/README.md) · [Self-hosting](deploy/README.md) ·
[Contributing](CONTRIBUTING.md) · [Examples and validation](examples/README.md)

Want to contribute? Start with the [external contributor quick start](CONTRIBUTING.md#quick-start-for-external-contributors)
and browse [`good first issue`](https://github.com/awakenworks/awaken/labels/good%20first%20issue)
or [`help wanted`](https://github.com/awakenworks/awaken/labels/help%20wanted).
You only need single-crate local checks to open a Draft PR — maintainers help
with formal proofs (TLA+/Kani) and heavy CI suites whenever a change touches them.

Examples, Console snippets and the README code projection share maintained
sources; `pnpm examples:check` detects stale projections and runs sample checks.

For deployment or integration support, see [AwakenWorks](https://awakenworks.com/enterprise?product=agents#apply).

## License

[Apache-2.0](LICENSE). Consult individual package or file metadata for the code
you adopt.
