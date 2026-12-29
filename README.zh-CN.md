<div align="center">

# Awaken Agents

**开源、可自托管的 Managed Agents 持久运行时 — Rust 打造。**

*无需重写现有代码。把 `baseURL` 指向一个 Rust 单二进制，立刻获得崩溃可恢复 Session、运行时硬审批与真隔离沙箱。*

**后端：** `Anthropic Managed Agents`（Python · TS · Go · Java）· **前端：** `Vercel AI SDK` · `AG-UI / CopilotKit` · **工具与 CLI：** `MCP` · `A2A` · `ACP`（`Claude Code` · `Codex`）

[![Release](https://img.shields.io/github/v/release/awakenworks/awaken?display_name=tag&color=0d9488)](https://github.com/awakenworks/awaken/releases)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-forbid(unsafe__code)-orange.svg)](formal/README.md)
[![Helm OCI](https://img.shields.io/badge/helm-oci%3A%2F%2Fghcr.io%2Fawakenworks%2Fcharts%2Fawaken-0f1689.svg)](deploy/charts/awaken/README.md)

[English](README.md) · **简体中文**

[快速开始](#快速开始) · [为什么选择 Awaken](#为什么选择-awaken) · [部署与使用场景](#不同场景如何部署与使用) · [嵌入 Rust SDK](#嵌入-rust-sdk) · [参考应用](examples/README.md) · [中文文档](https://awakenworks.com/zh/docs/agents/) · [llms.txt](https://awakenworks.com/zh/llms.txt)

</div>

<p align="center">
  <img src="docs/assets/console-hero-zh.png" alt="Awaken Agents 内嵌 Console：持久 Session 在写入生产文件前触发硬性人工审批门禁，输入文件保持只读隔离" width="100%" />
</p>

```diff
- client = Anthropic()                                  # 进程崩溃丢会话 · 工具无硬审批 · 无执行沙箱
+ client = Anthropic(base_url="http://127.0.0.1:8080")  # 持久日志 · 人工审批 · bwrap/容器/K8s 隔离沙箱
```

> **一次发布、同一份持久 Session、全主流协议互通。** 后端发起会话、React 前端实时流式续接、内核级工具审批拦截、刷新与进程重启不丢状态——开箱内置 **DeepSeek / Kimi** 预设，单二进制零 Node.js 依赖，从笔记本 SQLite 平滑演进到 Kubernetes 分布式集群。

---

## 快速开始

正式 Release 发布四平台 SHA-256 校验二进制、Cosign 签名 GHCR 镜像与官方 OCI Helm Chart（[完整制品与校验清单](deploy/README.md#release-artifacts)）。

### 1. 启动运行时（30 秒内就绪）

```sh
# 最快体验：Docker（带持久化数据卷）
docker run --rm -p 8080:8080 -v awaken-data:/var/lib/awaken ghcr.io/awakenworks/awaken:v1.0.1
```

```sh
# 或单二进制 — Linux / macOS（国内/内网加速可设置 AWAKEN_RELEASE_BASE_URL）
curl -fsSL https://github.com/awakenworks/awaken/releases/download/v1.0.1/install.sh -o install.sh
sh install.sh v1.0.1
awaken --no-browser
```

<details>
<summary>Windows PowerShell · Docker Compose · Kubernetes Helm · 从源码构建</summary>

**Windows（PowerShell）**（镜像加速可传入 `-ReleaseBaseUrl`）：
```powershell
Invoke-WebRequest https://github.com/awakenworks/awaken/releases/download/v1.0.1/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v1.0.1
awaken --no-browser
```

**Docker Compose** / **Kubernetes Helm**（支持 `all-in-one` 与 `split`，见 [Helm 文档](deploy/charts/awaken/README.md)）：
```sh
docker compose -f deploy/compose.yaml up -d
# 或 Kubernetes 部署：
helm install awaken oci://ghcr.io/awakenworks/charts/awaken --version 1.0.1 --namespace awaken --create-namespace
```

**从源码构建**（依赖见 [rust-toolchain.toml](rust-toolchain.toml) 与 [package.json](package.json)）：
```sh
pnpm install --frozen-lockfile
cargo build --locked -p awaken-cli --bin awaken -p awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand
./target/debug/awaken --no-browser
```

- 首次启动自动初始化 `~/.awaken` 与内嵌 IAM，并打印一次性 Setup Token（BYOK，无需云账号；请勿把模型 API Key 导出到服务端环境变量，统一在 Console 配置）。
- 二进制已内嵌完整 Console（运行时无需 Node.js）；可用 `--port` / `--data-dir` 定制，Linux Namespace 隔离需要 `bwrap`（[执行层级说明](deploy/README.md#local-execution-tiers)）。

</details>

### 2. 跑通第一条持久 Session（无需克隆仓库）

打开 <http://127.0.0.1:8080>，输入一次性 Setup Token，在 **Models & credentials** 连接任意模型（内置 **DeepSeek、Kimi、Anthropic、OpenAI、Gemini、OpenRouter** 或本机 **ACP**），在 **Quickstart** 发布 starter Agent 后直接用官方 SDK 调用：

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
    title="发布前检查",
    **scope,
)
client.beta.sessions.events.send(
    session.id,
    events=[{"type": "user.message", "content": [{"type": "text", "text": "给我一份两项要点的 API 评审清单。"}]}],
    **scope,
)
print(f"实时 Console（刷新或重启不丢状态）: http://127.0.0.1:8080/w/default/sessions/{session.id}")
```

刷新浏览器、对进程 `kill -9` 重启，或在 React 前端用 **Vercel AI SDK**（`POST /v1/ai-sdk/chat`）/ **AG-UI**（`POST /v1/ag-ui`）接管**同一个 `session.id`**，已提交事件、待审批票据与产物均完好无损（完整端到端 Node + React 示例见 [README.md](README.md#try-awaken) 与 [应用接入指南](examples/application/README.md)）。

---

## 为什么选择 Awaken

半天就能用 SDK 写出一个 AI Demo，但真进生产几乎全死在 4 件事上：**进程重启丢状态、危险工具无硬审批、代码裸跑在业务进程里、前后端与 CLI 历史割裂。**

Awaken 不是又一个要求你推倒重写的 Prompt 框架，而是放在你现有技术栈之下的**持久执行、安全治理与隔离沙箱底座**：

| 生产落地要求 | 纯模型 SDK | 进程内 Agent 框架 | **Awaken Agents** |
|---|---|---|---|
| **崩溃与刷新恢复** | 自行建库与重放状态 | 耦合在单一语言进程内 | **持久化提交日志 + 租约防脑裂故障转移** |
| **高风险工具管控** | 靠 Prompt 祈祷 | 手写回调与拦截分支 | **运行时硬性 HITL 审批 + 声明式 YAML 工具状态机** |
| **代码与文件隔离** | 裸跑在业务服务器进程 | 需额外拼装外部沙箱 | **原生 `bwrap` / 容器 / 加固 K8s Sandbox Pod（无数据库 Worker）** |
| **后端 + 前端 + CLI 统一** | 各端各自维护历史 | 锁定单一框架或语言 | **同一 Session 贯通 Managed Agents / AI SDK / AG-UI / MCP / A2A / ACP** |

### 运行时硬约束，而不是只靠 Prompt 祈祷

用声明式 YAML [工具状态机](docs/design/tool-state-machine.md) 在 Rust 内核强制约束工具调用顺序与审批边界——模型一旦试图跳过前置检查，在工具执行前就会被硬拦截：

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

### 单二进制本地起步，平滑演进至无数据库 Worker 的 K8s 集群

```mermaid
flowchart LR
  App["任意技术栈<br/>Python · TS · Go · Java · React"]
  Proto["标准协议层<br/>Managed Agents · AI SDK · AG-UI · MCP · A2A"]
  Awaken["Awaken 平台（Rust）<br/>单二进制 AllInOne 或 K8s 拆分<br/>Control · Coordinator · 无数据库 Worker"]
  Models["模型与本地 CLI<br/>DeepSeek · Kimi · Anthropic · OpenAI · Gemini · ACP"]
  Exec["隔离执行层<br/>MCP · 内置 Hands · bwrap / 容器 / K8s Pod"]

  App --> Proto --> Awaken
  Awaken --> Models
  Awaken --> Exec
```

- **把本机 Claude Code / Codex 纳入团队管控**：通过 [本机 ACP 接入](deploy/README.md#local-host-acp-on-a-split-worker) 路由到工作站 `acp:claude` / `acp:codex`——本机登录态不离机，Control 统一留存审计、策略与审批。
- **为安全评审而生**：全工作区 `unsafe_code = "forbid"`、[Kani 形式化证明与有界 TLA+ 模型](formal/README.md)、AEAD 凭据信封、封锁云 IMDS 的 K8s `NetworkPolicy`、GDPR 擦除围栏与 Cosign OIDC 签名发布。

> **适用边界**：恢复严格遵循已提交事实与策略；不确定的外部副作用需在重试前核对，预算准入不等于对所有任务成本做硬封顶。简单一次性脚本可能不需要如此完整的基础设施。

---

## 基于 Awaken 构建的真实参考应用

查看 [examples/](examples/README.md) 中全部可运行示例与指南：

| 目标场景 | 可运行示例 |
|---|---|
| **刷新不丢历史的 React 聊天前端** | [浏览器应用示例](examples/application/README.md#browser-use-the-same-history-through-ai-sdk)（后端换发短时 `aat_*` Token + Vercel AI SDK / AG-UI 续接同一 Session） |
| **带人工审批的代码修改代理** | [Coding TUI](crates/sdk/devtools/awaken-runtime-examples/examples/coding_agent/README.md) 或 Console 内置代码仓变更模板 |
| **完整多智能体参考应用** | [Cowork、Design 与 DeepSeek Harness](examples/README.md#full-reference-applications) |
| **Rust 进程内嵌入（无守护进程）** | [独立离线 SDK 示例](examples/sdk-consumer/README.md) |

## 嵌入 Rust SDK

构建自有进程的 Rust CLI / TUI / 桌面端或服务端时，可直接链接 `awaken-runtime`（无需独立守护进程），详见 [Rust SDK 指南](crates/sdk/runtime/awaken-runtime/README.md) 与 [独立离线示例](examples/sdk-consumer/README.md)。

## 不同场景如何部署与使用

<details>
<summary>展开查看完整部署拓扑矩阵与能力全景清单</summary>

| 场景 | 推荐部署方式 | 如何接入 | 关键安全与隔离边界 |
|---|---|---|---|
| **个人开发 / 本地试用** | 单二进制（`awaken`）或 Docker Compose | Console（`:8080`）发布 Agent；后端任意语言调 **Managed Agents** | 内嵌 IAM；Linux `bwrap` Namespace（macOS / Windows 默认本地 Workdir） |
| **小团队 / 单台云服务器** | 加固单节点 `awaken all-in-one` + TLS | 后端调 **Managed Agents**；前端由后端换发短时 Token 接 **AI SDK / AG-UI** | 持久 `data_dir` 与 `control-seal.key`；显式 `ai_sdk_browser_origins` |
| **企业级云原生集群** | Kubernetes Helm（`topology=split`）+ PostgreSQL（+ 可选 NATS） | 同一套 **Managed Agents / AI SDK / AG-UI / A2A / MCP** 接口 + 定时任务、Webhooks、OTel | 公私网端口分离 + `NetworkPolicy`；Vault CSI；加固每会话 K8s Sandbox Pod |
| **混合工作站（复用本机 CLI）** | 中心 Control/Coordinator + 本机 `awaken-worker` | 路由到本机 `acp:codex` / `acp:claude`（[本机 ACP 接入](deploy/README.md#local-host-acp-on-a-split-worker)） | 本机 CLI 登录态留在工作站本地，不上传给 Control |
| **嵌入自有 Rust 程序** | 链接 `awaken-runtime`（无守护进程） | 进程内直接嵌入 Runtime、工具、审批与存储 | 宿主 Rust 进程自行掌控存储与 IO 边界 |

**完整能力清单：**
- **工作流与运行时**：[工具状态机](docs/design/tool-state-machine.md)、Goal/Outcome 验收、子 Agent 委派、后台任务、上下文压缩、[Session 预算](crates/platform/session/awaken-session-contract/src/budget.rs)、[运行时扩展](docs/design/runtime-behavior.md#runtime-extension-surface)。
- **记忆与资源**：BLAKE3 内容寻址 Files、代码仓绑定、版本化 MemoryStores、Skills、[Linux FUSE 写穿挂载](crates/platform/sandbox/awaken-sandbox-memoryd/src/lib.rs)、[**Managed Dream**](docs/design/managed-dream.md) 离线记忆提炼（[资源文档](docs/design/resources-memory-files-skills.md)）。
- **模型与自动化**：OpenAI / Anthropic / Gemini 方言（7 大内置预设含 DeepSeek 与 Kimi — [模型目录](crates/platform/config/awaken-model-catalog/src/lib.rs)）、[Scheduled Deployments 定时任务与防 SSRF Webhooks](docs/design/managed-deployments.md#recovery-and-webhooks)。
- **安全与可观测性**：多租户 IAM、[Vault 与 AEAD 信封](docs/design/credentials-and-vaults.md)、[应用认证](docs/application-authentication.md)、GDPR 擦除围栏、[OpenTelemetry + PII 脱敏](crates/sdk/support/awaken-observability/src/lib.rs)、[形式化验证](formal/README.md)。

</details>

---

## 让你的 AI 编码助手帮你 5 分钟接入 Awaken

直接把 [`https://awakenworks.com/zh/llms.txt`](https://awakenworks.com/zh/llms.txt)（或 [AGENTS.md](AGENTS.md)、[OpenAPI](contracts/openapi.generated.json)、[Managed Agents 覆盖清单](contracts/anthropic-managed/operation-coverage.generated.json)、[Helm values](deploy/charts/awaken/values.yaml)）喂给 Claude Code、Codex、Cursor 或 Antigravity——不到 `20 KB` 的机器可读契约，无需翻源码即可自动完成对接。

## 社区、贡献与许可

- **文档与学习**：[完整文档](docs/README.md) · [更新日志](CHANGELOG.md) · [自托管指南](deploy/README.md) · [配套书籍与交互实验](https://awakenworks.com/book)
- **参与贡献**：仅需跑通单 crate 本地检查即可提交 Draft PR（涉及 Kani/TLA+ 形式化证明和重型 CI 由维护者协助）。从 [CONTRIBUTING.md](CONTRIBUTING.md#quick-start-for-external-contributors) 开始，浏览 [`good first issue`](https://github.com/awakenworks/awaken/labels/good%20first%20issue) 或 [`help wanted`](https://github.com/awakenworks/awaken/labels/help%20wanted)。
- **社区与支持**：主开发、Issue、PR 与签名发布以 [GitHub](https://github.com/awakenworks/awaken) 为单一权威源；企业部署或集成支持见 [AwakenWorks](https://awakenworks.com/zh/enterprise?product=agents#apply)。
- **许可证**：[Apache-2.0](LICENSE)（采用具体包或源码时请同时核对对应元数据）。
