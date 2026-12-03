# Awaken Agents 1.0 — YouTube Bilingual Publishing Plan

This guide organizes all **24 product videos** (21 recorded + 3 new integration/SDK stories) for the `@awakenworks-ai` YouTube channel with bilingual (`en` + `zh-Hans`) metadata, playlist structure, and chapter timestamps.

> **Website policy**: `awakenworks.com` does not self-host multi-hundred-MB MP4 files. Publish the MP4s + bilingual `.srt` caption tracks to YouTube, then reference YouTube links (or click-to-play `youtube-nocookie.com` embeds with local `.poster.png` covers) from the site.

---

## Playlist 1 — Awaken Agents 1.0 Core Showcase (English, 6 Videos)

Recommended channel trailer order for global developers and engineering leaders:

| # | Local MP4 | YouTube Title (EN) | YouTube Title (ZH) | Duration |
|---|---|---|---|---|
| 1 | `00-awaken-agents-overview.mp4` | From Call Notes to a Customer Follow-Up — Awaken Agents Overview | 从通话笔记到客户跟进邮件 — Awaken Agents 概览 | 1:28 |
| 2 | `05-survive-restart.mp4` | Survive a Server Restart Mid-Task Without Losing Approvals | 服务重启不丢状态：中断后接续审批与原任务 | 1:16 |
| 3 | `03-connect-anthropic-sdk.mp4` | Connect Your Backend via Anthropic Managed Agents SDK & Inspect in Console | 通过 Anthropic SDK 后端调用并在 Console 查看同一 Session | 0:57 |
| 4 | `04-human-controlled-action.mp4` | Human-Approved File Writes With Verifiable Source Provenance | 人工逐行审阅批准文件写入，保留完整源码与审批回执 | 1:40 |
| 5 | `06-scheduled-operation.mp4` | Scheduled Weekly Customer Feedback Briefs With Inspectable Sessions | 定时生成客户反馈周报：每次触发保留独立可审 Session | 1:22 |
| 6 | `02-build-agent.mp4` | Build, Test, Fix, and Publish an Immutable API-Review Agent (Full Walkthrough) | 从零构建、试跑修正并不可变发布 API 破坏性变更审查 Agent（完整实操） | 4:02 |

### Exact YouTube Chapters for `02-build-agent.mp4` (copy into YouTube Description)

```text
0:00 Overview: catch breaking API changes before release
0:24 Draft the reviewer & inspect model, tool, and boundary settings
1:28 Check release diff & run an isolated preview
1:56 Catch the missed status check & fix instructions (stale preview)
2:40 Verify both breaking changes & inspect lifecycle via AG-UI
3:13 Publish an immutable revision & test the published Agent
```

> **Note on `04-human-controlled-action.mp4`**: The 2026-12-02 take displays pre-cleanup commit SHA `623406f5903a` in caption 6. Mention this in the YouTube description or retake with `pnpm --dir web exec node record/record-all.mjs 04-human-controlled-action` (no external LLM key required).

---

## Playlist 2 — Enterprise Governance & Capability Deep-Dives (English, 7 Videos)

| # | Local MP4 | YouTube Title (EN) | YouTube Title (ZH) | Duration |
|---|---|---|---|---|
| 1 | `09-read-before-write.mp4` | Runtime-Enforced Read-Before-Write Guardrails (Not Just Prompting) | 运行时强执行「先读后写」策略：拒绝盲目覆盖未读文件 | 1:12 |
| 2 | `07-control-session.mp4` | Stop an Unwanted Pending Write, Archive History, and Reject Late Requests | 紧急叫停待审批写入、归档留证并拒绝后续逾期请求 | 1:26 |
| 3 | `11-account-bound-mcp-read.mp4` | Account-Bound MCP Reads With Explicit Selection & Human Approval | 显式账号绑定的 MCP 外部读取：拒绝静默切号，读前人工审批 | 1:42 |
| 4 | `08-durable-memory.mp4` | Durable Project Memory Across Fresh Conversations | 跨全新会话的持久化项目记忆：归档旧对话仍精准召回偏好 | 1:41 |
| 5 | `12-coordinate-specialists.mp4` | Bounded Multi-Agent Delegation With Verifiable Specialist Contributions | 有界多专家 Agent 协作：硬性限额 + 逐一核查专家真实产出 | 1:26 |
| 6 | `10-release-control-skill.mp4` | Reuse Your Team's Customer Follow-Up Procedure as a Skill | 用 Skill 封装并复用团队客户跟进写作规范 | 1:13 |
| 7 | `13-create-agent-conversation.mp4` | Author, Refine, and Test an Agent by Conversation Before Publishing | 对话式创作、迭代并隔离测试你的专属 Agent | 1:42 |

> **Display title note**: Use the public title above for `10-release-control-skill.mp4` instead of the internal filename slug.

---

## Playlist 3 — 中文 6 集实战入门 + 协议与 SDK 深度集成（9 支）

| 集数 | 本地文件名 | YouTube 标题（中文） | YouTube Title (EN) | 时长 / 状态 |
|---|---|---|---|---|
| 01 | `14-standalone-model-access.mp4` | 01 · 独立运行 Awaken，接入你自己的模型（BYOK） | 01 · Standalone Setup: Connect Your Own Model (BYOK) | 0:55 · 已录制 |
| 02 | `15-policy-agent-from-conversation.mp4` | 02 · 一句话创建费用审核 Agent，只读挂载政策试跑 | 02 · Author an Expense-Review Agent From Conversation & Mount Read-Only Policy | 1:30 · 已录制 |
| 03 | `16-refine-test-publish.mp4` | 03 · 对话修改草稿、过期重测与不可变发布 | 03 · Refine Draft, Re-Verify Stale Preview, and Publish Immutable Revision | 1:50 · 已录制 |
| 04 | `17-inspect-agent-configuration.mp4` | 04 · 看清 Agent 能用什么、受什么限制 | 04 · Inspect Exact Model, Read-Only Tools, and Resource Boundaries | 0:59 · 已录制 |
| 05 | `18-backend-sdk-and-revocation.mp4` | 05 · 用后端 SDK 调用已发布 Agent，并即时撤销测试凭据 | 05 · Call Published Agent via Backend SDK & Revoke Test Credentials | 1:07 · 已录制 |
| 06 | `19-resume-local-session.mp4` | 06 · 真实重启服务后，回到同一个 Session 继续追问 | 06 · Restart Local Service & Resume the Exact Same Session | 0:53 · 已录制 |
| 07 | `22-connect-frontend-and-sdk.mp4` | 07 · 把已发布 Agent 同时接入 Vercel AI SDK、AG-UI 与后端 SDK | 07 · Connect One Published Agent via Vercel AI SDK, AG-UI, and Backend SDK | 脚本就绪（需 Live Model Key） |
| 08 | `23-export-agent-as-mcp-server.mp4` | 08 · 把 Awaken 暴露为受控 MCP Server，给外部工具安全调用 | 08 · Export Awaken as a Controlled Streamable HTTP MCP Server | 脚本就绪（需 MCP Bearer Token） |
| 09 | `24-embedded-rust-sdk.mp4` | 09 · 不部署平台也能用：用 Awaken Rust SDK 写出嵌入式 Agent | 09 · Embedded Rust SDK: Run awaken-runtime & Sealed Provider Without a Server | 脚本就绪（离线确定性可录） |

---

## Playlist 4 — 中文旗舰总览与高频体验（2 支）

| # | 本地文件名 | YouTube 标题（中文） | YouTube Title (EN) | 时长 |
|---|---|---|---|---|
| 1 | `20-build-call-controlled-agent.mp4` | 2 分半端到端：把可控的住宿费审核 Agent 接入你的应用 | End-to-End in 2.5 Min: Build, Publish, and Call a Controlled Expense Agent | 2:27 |
| 2 | `21-conversation-materials.mp4` | 跨对话带入文件与上次讨论快照，继续推进工作 | Bring Files & Selected Prior Discussion Snapshots Into a New Conversation | 1:34 |

---

## Bilingual Subtitle Tracks (`.srt`)

Every recorded video in `web/record/out/` has paired bilingual subtitle tracks ready for YouTube Studio (**Subtitles → Add language**):
- English videos (`00`, `02`–`13`): `<slug>.srt` (`en`) + `<slug>.zh-Hans.srt` (`zh-Hans`)
- Chinese videos (`14`–`21`): `<slug>.srt` (`zh-Hans`) + `<slug>.en.srt` (`en`)

## Recording Commands for the 3 New Integration & SDK Stories

```bash
# 24 — Embedded Rust SDK (offline, no external LLM key needed; requires local all-in-one backend)
AWAKEN_RECORD_FORCE=1 node web/record/record-all.mjs 24-embedded-rust-sdk

# 23 — Controlled MCP Server export (requires matching mcp_bearer_token)
AWAKEN_RECORD_FORCE=1 AWAKEN_RECORD_MCP_TOKEN=<token> node web/record/record-all.mjs 23-export-agent-as-mcp-server

# 22 — Frontend Vercel AI SDK + AG-UI + Managed Session (requires operator-authorized live provider key)
AWAKEN_RECORD_FORCE=1 DEEPSEEK_API_KEY=<key> node web/record/record-all.mjs 22-connect-frontend-and-sdk

# Optional: retake 04 to bind the current origin/main SHA (deterministic, no external LLM key needed)
AWAKEN_RECORD_FORCE=1 node web/record/record-all.mjs 04-human-controlled-action
```
