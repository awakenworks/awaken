# Awaken Agents

[English](README.md) | **简体中文**

**开源、可自托管的云原生 AI Agent 运行时 — Rust 打造底座，全栈任意语言接入。**

发布一次 Agent，在**同一份持久 Session** 之上同时打通 **Managed Agents**（Python / TypeScript / Go / Java 后端）、**Vercel AI SDK 与 AG-UI**（React / Next.js / CopilotKit 前端）、**MCP**（任意语言工具）与 **A2A / ACP**（多智能体与编码代理）——无需会 Rust，也支持在 Rust 进程内直接嵌入 `awaken-runtime`。内置崩溃恢复、工具人工审批（HITL）、声明式流程约束与多级隔离沙箱。

[快速开始](#快速开始) · [部署与使用场景](#不同场景如何部署与使用) · [嵌入 Rust SDK](#嵌入-rust-sdk) · [自托管与 Helm](deploy/README.md) · [示例](examples/README.md) · [中文官网文档](https://awakenworks.com/zh/docs/agents/) · [llms.txt](https://awakenworks.com/zh/llms.txt)

```mermaid
flowchart LR
  App["您的应用（任意语言）<br/>Python · TypeScript · Go · Java · React"]
  Proto["标准协议层<br/>Managed Agents · AI SDK · AG-UI · A2A · MCP"]
  Awaken["Awaken 平台（Rust 底座）<br/>单二进制 AllInOne 或 K8s 拆分<br/>Control · Coordinator · 无数据库 Worker"]
  Models["模型与本地 Harness<br/>DeepSeek · Kimi · Anthropic · OpenAI · Gemini · ACP"]
  Exec["工具与隔离沙箱<br/>MCP · 内置 Hands · bwrap / 容器 / K8s Pod"]

  App --> Proto --> Awaken
  Awaken --> Models
  Awaken --> Exec
```

## 为什么选择 Awaken

- **一次发布、同一 Session、全主流协议互通**：单二进制开箱即用（运行时无需 Node.js 或 Rust）。后端通过 **Managed Agents**（官方 Anthropic SDK）调用，Web 与 Copilot 前端通过 **Vercel AI SDK / AG-UI** 直接读写**同一份持久 Session 历史**，自定义工具接 **MCP**，多智能体与本地 CLI 接 **A2A / ACP**。
- **持久化 Session 与崩溃恢复**：会话事件、审批票据与子 Agent 委派按提交事实落盘，断线、刷新页面或进程重启后均可继续同一任务。
- **运行时硬约束，而非只靠 Prompt**：支持工具权限策略（允许 / 拒绝 / 暂停等待人工审批）、声明式 JSON/YAML [工具状态机](docs/design/tool-state-machine.md) 与 Goal/Outcome 结果验收。
- **本地起步，原生云原生**：开发机上单二进制 + SQLite 秒级启动（Linux 默认 `bwrap` Namespace 隔离，macOS / Windows 默认本地 Workdir，强隔离场景使用容器或 K8s 沙箱）；生产通过官方 Helm Chart 平滑拆分 Control / Coordinator / **无数据库 Worker** + PostgreSQL + 原生 `kube` 加固 Sandbox Pod + Vault CSI + OpenTelemetry。
- **高可信工程质量**：全工作区 `unsafe_code = "forbid"`、[Kani 形式化证明与有界 TLA+ 模型](formal/README.md)、接收方专属 AEAD 凭据信封、防 SSRF Webhooks 与 Cosign OIDC 签名发布。

## 不同场景如何部署与使用

| 场景 | 推荐部署方式 | 如何接入与使用 | 关键安全与隔离边界 |
|---|---|---|---|
| **个人开发 / 本地试用** | 单二进制（`awaken`）或 Docker Compose | Console（`:8080`）发布 Agent；后端用任意语言调 **Managed Agents** | 内嵌 IAM；Linux `bwrap` Namespace（macOS / Windows 默认本地 Workdir） |
| **小团队 / 单台云服务器** | 加固单节点 `awaken all-in-one` + TLS | 后端调 **Managed Agents**；Web 前端由后端换发短时 Token 接 **AI SDK / AG-UI** | 持久 `data_dir` 与 `control-seal.key`；显式 `ai_sdk_browser_origins`；Namespace/Container 沙箱 |
| **企业级多租户云原生** | Kubernetes Helm（`topology=split`）+ PostgreSQL（+ 可选 NATS） | 同一套 **Managed Agents / AI SDK / AG-UI / A2A / MCP** 接口 + 定时任务、Webhooks、OTel | 公私网端口分离 + `NetworkPolicy`；K8s Secret / Vault CSI；加固每会话 K8s Sandbox Pod |
| **高风险工具与审批流** | 任意启用 Namespace、Container 或 K8s 沙箱的拓扑 | 组合 **HITL 工具人工审批**、[工具状态机](docs/design/tool-state-machine.md) 与任意语言 **MCP** 工具 | 共享或不受信任工作负载禁止使用 `sandbox_tier = "local"` |
| **混合工作站（复用本机 CLI）** | 中心 Control/Coordinator + 本机 `awaken-worker` | 路由到本机 `acp:codex` / `acp:claude`，详见 [本机 ACP 接入](deploy/README.md#local-host-acp-on-a-split-worker) | 本机 CLI 登录态留在工作站本地，不上传给 Control |
| **嵌入自有 Rust 程序** | 不部署守护进程，直接链接 `awaken-runtime` | 在 Rust 进程内直接嵌入 Runtime、工具、审批与存储 | 宿主 Rust 进程自行掌控存储与 IO 边界 |

## 快速开始

正式 Release 从 GitHub（唯一规范构建与签名源）发布四平台二进制、Cosign 签名镜像与官方 OCI Helm Chart（[完整制品与校验清单](deploy/README.md#release-artifacts)）。

**Linux / macOS**（国内或内网镜像加速可设置 `AWAKEN_RELEASE_BASE_URL`，保持 SHA-256 校验不变）：

```sh
curl -fsSL https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.sh -o install.sh
sh install.sh v1.0.0
awaken --no-browser
```

**Windows（PowerShell）**（镜像加速可传入 `-ReleaseBaseUrl`）：

```powershell
Invoke-WebRequest https://github.com/awakenworks/awaken/releases/download/v1.0.0/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v1.0.0
awaken --no-browser
```

**Docker Compose**（本地评估）/ **Kubernetes Helm**（支持 `all-in-one` 与 `split`，见 [Helm 文档](deploy/charts/awaken/README.md)）：

```sh
docker compose -f deploy/compose.yaml up -d
# 或 Kubernetes 部署：
helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version 1.0.0 --namespace awaken --create-namespace
```

<details>
<summary>从源码构建与本地启动说明</summary>

依赖版本见 [rust-toolchain.toml](rust-toolchain.toml) 与 [package.json](package.json)（Node.js 22+、pnpm）：

```sh
pnpm install --frozen-lockfile
cargo build --locked -p awaken-cli --bin awaken -p awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand
./target/debug/awaken --no-browser
```

- 首次启动会自动初始化 `~/.awaken`、启用内嵌 IAM 并输出一次性 Setup Token（自带模型 Key，无需云账号；请勿把模型 API Key 导出到服务端环境变量，统一在 Console 配置）。
- 二进制已内嵌完整 Console（运行时无需 Node.js）；可用 `--port` / `--data-dir` 调整，Linux Namespace 隔离需要 `bwrap`（[执行层级说明](deploy/README.md#local-execution-tiers)）。

</details>

### 发布并接入第一个 Agent（前后端任意技术栈，共享同一 Session）

1. 打开 <http://127.0.0.1:8080>，输入一次性 Setup Token，在 **Models & credentials** 中配置模型（内置预设：**DeepSeek、Kimi、Anthropic、OpenAI、OpenRouter、Google AI Studio、Vertex AI** 或受支持的 ACP 运行时）。
2. 在 **Quickstart** 中发布 **Task assistant**，从 **Integrate** 复制 **Agent ID** 与 **Environment ID**，并在 **Access** 创建专属 Workspace Service API Key。
3. 按你的技术栈选择入口——以下协议全部读写**同一个已发布 Agent 与同一份持久 Session**：

| 接入面 | 协议 / SDK | 端点 / 绑定方式 |
|---|---|---|
| **后端服务（Python / TS / Go / Java）** | **Managed Agents**（官方 Anthropic SDK 或 HTTP） | `/v1/agents`、`/v1/sessions` |
| **Web 与 Copilot 前端（React / Next.js / CopilotKit）** | **Vercel AI SDK** · **AG-UI**（后端换发短时 Token） | `POST /v1/ai-sdk/chat` · `POST /v1/ag-ui`（含 `/threads/{id}/messages`） |
| **自定义工具（任意语言）** | **MCP**（出站工具服务与受控入站导出） | Agent `mcp_servers` · `/v1/mcp` |
| **多智能体与编码代理** | **A2A** · **ACP**（`codex`、`claude` 等） | `/v1/a2a`、`/.well-known/agent-card.json` · ACP 运行时绑定 |

运行后端示例（Managed Agents），随后也可用同一个 `AWAKEN_SESSION_ID` 启动 React 聊天前端（Vercel AI SDK）续接历史（完整代码见 [README.md](README.md#try-awaken) 与 [应用接入指南](examples/application/README.md)）：

```sh
export AWAKEN_AGENT_ID=your-published-agent-id
export AWAKEN_ENVIRONMENT_ID=your-environment-id
export AWAKEN_API_KEY=your-workspace-service-api-key
pnpm --filter @awaken/application-example managed -- "Reply with a two-item API review checklist."
```

## 嵌入 Rust SDK

构建自有进程的 Rust CLI / TUI / 服务时，可直接嵌入 `awaken-runtime`（无需独立守护进程），详见 [Rust SDK 指南](crates/sdk/runtime/awaken-runtime/README.md) 与 [独立离线示例](examples/sdk-consumer/README.md)。

## 能力全景与边界

| 领域 | 核心能力 | 文档 |
|---|---|---|
| **工作流与运行时** | 声明式工具状态机、Goal/Outcome 验收、子 Agent 委派、后台任务、上下文压缩、Session 预算 | [工具状态机](docs/design/tool-state-machine.md) · [运行时扩展](docs/design/runtime-behavior.md#runtime-extension-surface) · [预算](crates/platform/session/awaken-session-contract/src/budget.rs) |
| **记忆与资源** | BLAKE3 内容寻址 Files、代码仓绑定、版本化 MemoryStores、Skills、Linux FUSE 写穿挂载、**Managed Dream**（跨会话离线记忆提炼） | [资源文档](docs/design/resources-memory-files-skills.md) · [Managed Dream](docs/design/managed-dream.md) · [FUSE](crates/platform/sandbox/awaken-sandbox-memoryd/src/lib.rs) |
| **模型与自动化** | OpenAI / Anthropic / Gemini 方言（7 大内置预设含 DeepSeek 与 Kimi）、Scheduled Deployments 定时任务、防 SSRF Webhooks | [模型目录](crates/platform/config/awaken-model-catalog/src/lib.rs) · [部署与 Webhooks](docs/design/managed-deployments.md#recovery-and-webhooks) |
| **安全与云原生** | 多租户 IAM、Vault 与 AEAD 凭据信封、无数据库 Worker、加固 K8s Sandbox Pod（`NetworkPolicy`、反向回连、`ownerReference` 回收）、GDPR 擦除、OpenTelemetry + PII 脱敏 | [凭据与保险库](docs/design/credentials-and-vaults.md) · [应用认证](docs/application-authentication.md) · [可观测性](crates/sdk/support/awaken-observability/src/lib.rs) |
| **形式化与供应链** | `unsafe_code = "forbid"`、Kani 生产核证明与有界 TLA+ 模型、Cosign 签名镜像与 `verification.json` 清单 | [形式化验证](formal/README.md) · [发布产物](deploy/README.md#release-artifacts) |

> **适用边界**：恢复严格遵循已提交事实与策略；不确定的外部副作用需在重试前核对，预算准入不等于对所有任务成本做硬封顶。简单一次性脚本可能不需要如此完整的基础设施。

## 文档、AI 编码代理索引与许可

- **文档与学习**：[完整文档](docs/README.md) · [自托管指南](deploy/README.md) · [贡献指南](CONTRIBUTING.md) · [参考实现](examples/README.md#full-reference-applications) · [配套书籍与交互实验](https://awakenworks.com/book)
- **参与贡献**：可先阅读 [外部贡献者快速上手](CONTRIBUTING.md#quick-start-for-external-contributors) 并浏览 [`good first issue`](https://github.com/awakenworks/awaken/labels/good%20first%20issue) / [`help wanted`](https://github.com/awakenworks/awaken/labels/help%20wanted) —— 仅需跑通单 crate 本地检查即可提交 Draft PR（涉及 TLA+/Kani 形式化证明和重型 CI 时由维护者协助）。
- **AI 编码代理 / LLM 索引**：[AGENTS.md](AGENTS.md) · [awakenworks.com/zh/llms.txt](https://awakenworks.com/zh/llms.txt) · [OpenAPI](contracts/openapi.generated.json) · [Managed Agents 覆盖清单](contracts/anthropic-managed/operation-coverage.generated.json) · [Helm values](deploy/charts/awaken/values.yaml)
- **社区与支持**：主开发、Issue、PR 与签名发布以 [GitHub](https://github.com/awakenworks/awaken) 为单一权威源；企业部署或集成支持见 [AwakenWorks](https://awakenworks.com/zh/enterprise?product=agents#apply)。
- **许可证**：[Apache-2.0](LICENSE)（采用具体包或源码时请同时核对对应元数据）。
