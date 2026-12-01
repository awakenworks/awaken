# Web UI 设计与实现方案

> 本文描述 awaken 管理台的当前作用域和信息架构。早期草案中的
> `Workspace ▸ Project` 设计已被 ADR-0048 的 2026-07-10 修订取代，
> 不再是实现依据。

## 1. 产品边界

awaken 的治理层级只有：

```text
Cloud:         Organization -> Workspace -> Managed resources
Single host:   (default Organization, hidden) -> Workspace -> Managed resources
```

awaken 不定义 Project、ProjectId、Project API key、Project 路由或
`ScopeRef::Project`。Agent、Environment、Session、Vault、MemoryStore、
Deployment、Skill、File、模型供给和推理凭证都位于 Workspace 内。

awaken-flow 可以在自己的编排域中定义
`Organization -> Workspace -> Project`，但向 awaken 发起调用前必须把 flow
Project 解析为一个已授权的 awaken Workspace 请求。Project 和 WorkUnit
不得进入 awaken 的 API、配置快照、资源仓储、运行时或授权判断。

这一行为与 Anthropic Managed Agents 一致：stock SDK 使用 `/v1/...`，认证
上下文选择 Workspace，不要求客户端再提供 Project。awaken 的显式
`/v1/workspaces/{workspace_id}/...` 路径只用于自托管管理、调试和平台代理；
它与裸路径访问同一个 Workspace 聚合，不增加一层租户。

## 2. 设计原则

Native 的主任务是开发者把一个可复用 Agent 接入自己的应用：编辑定义 → 试跑并
检查结果 → 审阅并发布 → 接入应用。首用清单围绕这条路径；不把 Workforce 的
业务流程与首个成果计入 Native 的完成状态。平台维护者的模型、凭证和环境任务
仍在各自原有页面，按真实 capability 呈现，不新增 persona、权限或导航模式。
每屏保持一个主要动作，技术证据按需展开；跨页与失败恢复保留未提交输入、原请求
身份和冻结的版本。保存与发布的回执不能被显示为运行或业务结果已经成功。

1. **Workspace 是唯一公开作用域。** 所有列表、详情、创建和运行操作都在
   当前 Workspace 下执行。
2. **本地模式隐藏 Organization。** 未登录模式使用部署配置给出的默认
   Workspace；默认 Organization 只用于云端外层归属，不进入资源对象。
3. **认证选择主体，授权判断操作。** API key、Bearer token 或云端登录态由
   PEP 验证，并由 PDP 判断该主体能否在目标 Workspace 执行动作。
4. **资源服务不感知 IAM。** PEP 将已验证的 `WorkspaceId + Operation` 交给
   资源应用服务；资源仓储只维护 Workspace 分区、状态、CAS、引用和回收栅栏。
5. **stock SDK 保持兼容。** 裸 `/v1/...` 从可信认证上下文取得 Workspace；
   本地无登录模式从显式部署配置取得默认 Workspace。请求体不增加
   `organization_id` 或 `project_id`。
6. **配置只解析一次。** Agent 发布时解析模型、凭证引用和资源配置版本；
   Session/dispatch 使用已发布快照，不在运行路径二次解释作用域或策略。

## Collection recovery and accessible destinations

List reads distinguish loading, successful empty results, retained data and
failed reads. A failed read must not assert that the Workspace has no resources
or suggest creating a replacement. The original query's explicit retry is the
recovery action; it does not create a resource or replay a mutation. File and
Artifact views share FileCatalog, and all failures retain ApiProblemNotice as
the single diagnostic presenter. Session and Dream destinations are real links
reachable by keyboard and usable in a new tab, rather than mouse-only row
handlers. Dream query identity includes the current Workspace. Capability-only
legacy pages retain their explicit fallback and do not expose hidden raw JSON
to screen readers as a substitute for a user workflow.

Memory editing and Dream comparison share one complete, scoped content query.
The existing cursor reader fetches all pages before publishing a result, so a
failed continuation cannot become an empty or zero-change comparison. Both
views invalidate that same query after edits; capabilities are observed through
the existing shared hook. Store content and policy caches, Dream reads, and
Vault credentials retain the Workspace coordinate. Memory and Vault workspaces
reset transient drafts on a scope handoff; selected Store/server identities are
resolved only against the current scoped catalog. Dream comparisons identify
current mutable store contents rather than claiming historical input snapshots.
The first-use run milestone requires a visible committed reply from an idle
Session for an authored, published Agent, with no current failure or pending
decision. Session creation, a live preview, internal model checks and temporary
draft trials do not complete it. The shared complete-history reader/cache owns
this observation; the checklist starts no privileged review or execution. A
recorded reply remains separate from human review or acceptance.

Memory uses the existing URL for `view`, `store`, `store_tab` and Dream filters;
MCP uses `server`. Back/reload re-resolves these identities against the original
scoped readers, never a parallel selection store. Dream detail carries only the
bounded Memory presentation coordinates back to its source/output Store.
Unavailable identities remain explicit and never select a first catalog row.
Memory editing retains the shared unsaved-change guard before navigation.
Artifact Folders and List reuse one Session provenance link. Sandbox timing
requires a successful binding read: loading, failure and absent data cannot
present eager provisioning.

Environment creation freezes one command id and exact policy reference before
calling the existing atomic application. The policy keeps its independent
owner. Unknown create responses retain the exact intent for keyed replay;
committed receipt facts are displayed separately from registration completion.
Unkeyed edit/archive uncertainty offers a current-state read, never an automatic
write replay. The Environment command boundary remains in ADR-0072.

The Agent header exposes a visible action for creating or adjusting with the
existing Console Assistant. It dispatches the original presentation request to
the already mounted conversation; opening it neither creates a Session nor
sends a turn. Without a managed execution surface the manual editor remains
available. Context rows place long status descriptions below their values,
preserving the original facts, ordering and drawer actions across narrow and
RTL layouts.

## 3. 信息架构

```text
┌ Sidebar ─────────────────────┐┌ Main ───────────────────────────────┐
│ [A] <workspace>  Workspace ▾ ││ page title / actions               │
│ [ Search…              ⌘K ] ││                                    │
│ 常用（始终显示）             ││ selected Workspace surface         │
│  概览 Overview               ││                                    │
│  Agents                      ││ empty state: purpose +             │
│  会话 Sessions               ││ recommended next step              │
│  运行环境 Environments       ││                                    │
│  定时运行 Scheduled runs     ││                                    │
│ 资源 Resources ▸（默认收起） ││                                    │
│  技能 · 文件 · 记忆 · 产物   ││                                    │
│ 集成 Integrations ▸          ││                                    │
│  模型与凭证 · MCP 服务器 ·   ││                                    │
│  Webhooks · 对外 API         ││                                    │
│ 治理 Governance ▸            ││                                    │
│  访问密钥 · 运行时密钥       ││                                    │
└──────────────────────────────┘└────────────────────────────────────┘
```

- `paths.ts` 的 `NAV` 是唯一导航表。`workspace` 组始终显示；`resources`、
  `integrations`、`governance` 三组默认收起，当前路由位于组内时自动展开。
- `rail: false` 的页面（Quickstart）仍有路由并可在 ⌘K 中搜索，但不占侧栏，从概览和
  Agents 进入。A2A 并入对外 API（旧地址重定向到 `protocols#a2a-federation`）。
- 设置页已取消：语言与外观在账户菜单的“偏好”里；运行时与 harness 集成在“模型与凭证 →
  高级”。旧的 `/settings`、`/credentials` 地址重定向到 `models#models-advanced`。
- 托管模型供给（`byok_enabled=false`）把“模型与凭证”显示为“模型”，分组不变。
- 页首只显示页面标题。页面用途与“推荐下一步”只在该页的空状态里出现
  （`PageNextStep`），不在已有内容的页面上常驻。
- 术语：Deployment 显示为“定时运行”；Vault 在中文界面统一为“运行时密钥 /
  密钥组”，`vault` 只作为 API 资源类型出现；Agent 不译为“智能体”；Sandbox 译为
  “沙箱”；全局助手只叫“控制台助手 / Console Assistant”。
- 云端登录时可切换用户有权访问的 Workspace。
- 单机无登录模式不显示 Organization 选择器；只有一个配置好的默认 Workspace
  时也可隐藏 Workspace 切换器。
- 独立使用默认采用嵌入式本地 IAM，不要求 Cloud 账户。首次浏览器授权及单次
  交接沿用 [ADR-0070](../adr/0070-local-browser-session-bootstrap.md)；显式 Cloud
  部署仍使用原有授权入口。
- 首次授权失败或过期时，原页面提供 `awaken console` 的复制命令与手动输入，
  自定义安装沿用相同的 `--config` 或 `--data-dir`。服务无需重启；重发权限由
  现有 IAM 的 Org 凭证管理校验，页面不自行创建授权。成功后沿用原页面位置，
  已登录浏览器直接复用原会话。
- 控制台助手（Console Assistant）使用浮层，不成为另一种作用域或资源所有者。

### 3.1 部署能力决定供给呈现

本地和 Cloud 使用同一模型目录与发布契约，但不向用户呈现相同的基础设施任务：

| 部署能力 | 模型目录 | 推理凭证 / Provider 连接 | Endpoint / Dialect | 模型测试 |
|---|---|---|---|---|
| 本地 / BYOK | 显示已发现模型 | 显示并允许配置 | 作为高级连接事实显示 | 建立临时 Session，自动发送一次真实请求；失败可重试 |
| Cloud 托管 | 按原始 Provider 分组显示全部已发布模型 | 不显示；由 Cloud 托管 | 不显示；属于运维路由事实 | 不提供连接配置测试；实际 Agent Run 是用户可执行验证，健康探测属于 Cloud Operations |

Cloud 托管时 Models 留在“集成”组并显示为“模型”；不呈现凭证入口，也不把目录缺失解释为
租户需要配置 Provider。`ConfigCapabilitiesView.models` 是唯一呈现开关。前端不得根据域名、环境变量或
目录内容猜测部署模式，也不得另存一份 `is_cloud` 状态。Cloud 模型列表是
Cloud 已确认 Provider 路由的只读投影；隐藏 Endpoint 和凭证不会改变发布或
执行事实。

模型测试只在 `byok_enabled=true` 时出现。它不是目录健康检查：创建临时
Session 后必须自动提交一条固定的无工具测试消息，并显示创建中、执行中、失败和
重试结果。Cloud Hosted 的模型健康由 Fleet / Provider Operations 观测，普通用户
通过正常 Agent Run 验证使用结果，不能从管理 UI 绕过 Hosted admission、配额或
计费边界直连 Provider。

Model connection checks and MCP checks share the existing publication-to-Session
preparation controller. Control remains the validation and publication authority;
the browser retains the saved revision, acknowledged publication, exact Session
request and idempotency identity. An unknown response resumes that stage without
saving again or following a newer Agent revision. Workspace handoff fences every
write boundary. Localized titles are frozen before the original create attempt.

### 3.1.1 Complete configuration versions

Clients needing complete Agent history can read
`/v1/config/agents/{id}/versions`, a read-only projection over the existing
scoped configuration revisions and publication records. It preserves canonical
ModelSelection, including Catalog endpoint identities, ACP options and
automatic/profile selection. The official Managed Agent model string remains
unchanged; an unrepresentable selection uses the config plane rather than
losing its qualifiers in a public-wire projection.

Both adapters share one revision-visibility predicate: a durable published
revision is visible, and only the current disabled/archived lifecycle revision
is additionally visible. A newer unpublished draft never enters published
history. Visible revisions are newest first, with a positive before-revision
cursor, default page size 100 and maximum 500. Invalid bounds or unknown query
fields are rejected. The first page's head is the current visible revision;
this endpoint adds no version store, publication or execution authority.

Each page contains `data` and `next_page`; each row retains the existing full
configuration fields, a positive `version`, and optional `created_at`/`updated_at`
epoch milliseconds. Missing durable evidence is not replaced with an invented
timestamp or a different revision. The same Workspace read permission and
scoped repository lookup as the configuration point-read protect history.
Console history and comparisons consume this same complete configuration read.
One React Query resource owns visible history and its head; unpublished drafts
never enter published tests. Creating a test still uses the existing exact
Agent-version/Environment Session command, idempotency and cleanup.

### 3.1.2 Model selection and connection management

Models is one entry with a model-first directory and a secondary Connections
view when BYOK is enabled. The directory precedes provider connection metadata;
one page-level Add model access action stays available for empty, metadata-only,
failed and populated catalogs. Provider forms open only for an explicit add/update;
runtime installation and compatibility diagnostics remain under Models & credentials → Advanced and the
selected Agent's execution settings. A known model is not labelled runnable
from Offering status alone. Directory, picker and detail actions consume the
existing executable-model projection. A read failure remains a recoverable
read failure, never an empty catalog or a missing credential. The Agent context row labels a ready
catalog/credential join neutrally as "Execution configured"; it does not show
a green Connected claim. A real trial run remains separate execution evidence.

Model details keep provider, endpoint, dialect, access kind and executor attached
to each source. Selecting a source authors the existing ModelSelection Target;
same-name models do not collapse distinct routes. Account selection remains the
existing credential/Profile publication responsibility, because directory
options do not attest one specific account.
The source is labelled as a Workspace provider connection (BYOK) or Awaken Cloud,
with its credential owner explained in the source choice. In mixed directories,
Cloud sources never inherit BYOK endpoint disclosure, credential setup or the
local model-test publication action from a neighboring direct source. Choosing
a different source remains an explicit draft edit, never an automatic fallback.
Directory and Agent picker reuse the source label next to every model option,
including a model with just one available source. The editor keeps that source
visible after selection. Non-ready or failed discovery points back to the same
Models view for diagnosis; it does not assume that a missing supplier key caused
every unavailable Cloud or direct route. Integration-secret guidance points to
Runtime secrets, while model access guidance points to Models.
Assistant prerequisites are notices around its existing composer, not alternate
pages that unmount the user's input. Draft text remains editable while sending
waits for setup. Existing Sessions retain their transcript and frozen execution
configuration during catalog read failures. Embedded setup opens the Agent
editor's existing Models Drawer and returns to the same conversation.

The Agent editor reuses its existing Models Drawer. Selection patches the same
Draft and returns to its mounted conversation; no automatic publication or
parallel setup Session occurs. Standalone selection passes a source coordinate
to the new-Agent editor, which accepts it only by matching current executable
options. Connection success invalidates that same query as well as catalog and
credential metadata. Provider connection retries retain the original command
identity and payload after an unconfirmed result. The existing modal refusal
contract protects that request until the explicit retry settles it; the enclosing
Agent Drawer forwards the same refusal. The route's existing unsaved-change
guard also warns before navigation or reload can discard the local request.
There is one active navigation guard per route, including embedded setup.

The connection dialog has one title and a vertical primary form: provider,
authentication, then the chosen credential fields. Provider-specific and
advanced fields use a responsive grid; authentication and secret entry never
share a wrapping flex row. The provider's descriptor remains the owner of its
setup-documentation link. The form explains that a provider key is obtained
from the provider's console and is distinct from an Awaken service key.

External API (formerly API & protocols) starts with the deployment's credential handoff, before the
protocol directory. Local IAM links to the existing Access issuer; Hosted uses
the projected suite origin to open Cloud Developer API in another tab, retaining
the original Agent/Environment guide. Without a suite projection it explains
the administrator handoff rather than guessing a Cloud address. Explicit
no-login discovery explains that no service key is needed. Pending or failed
capability reads show loading or read recovery, never an inferred issuer.
The page then supplies the connection address, SDK example and link back to
durable Session evidence. These are views over the existing IAM, Cloud key and
application-token owners, with no browser-side token issuer or new key store.

There is one first-use journey, `lib/setup-journey.ts`: Connect a model →
Create an Agent → Run it → optionally connect your app (连接模型 → 创建 Agent → 运行 → 可选接入).
Overview leads with it as a checklist; Quickstart and the post-run integration
hint show the same four destinations. Model, Agent and run are fact-backed
first-reply milestones; app integration is subsequent guidance, not a fourth
completion requirement. A milestone is done only from an existing server read
(a ready executable model, a published authored Agent, an inspectable committed
reply from its settled Session); unknown or
failed reads are not done, and the integration step has no receipt so it is
never claimed. The counter includes only the offered fact-backed milestones;
it cannot remain at 3/4 because an untracked guide has no completion receipt.
The first open step carries the page's single primary action. Once the model,
Agent and run milestones are done the checklist folds into a closed disclosure
whose heading states that a first reply was recorded. The original Session
remains the place to inspect that reply; this is not human review or acceptance.
Without a managed runtime, completing the two configuration milestones does
not claim a first reply. Run and integration steps follow the `managed_runtime` gate. The
checklist is not a readiness score and repeats no configuration controls; it
is followed by Agent drafts and recent Sessions, whose header carries the
active/running counts.

Unchanged owners: Catalog, ProviderConnectionService, Credential Vault,
executable-model planning, Agent Draft/publication and Managed Session.
Modified owners: the existing Models/Provider form, Agent picker, Settings,
their tests and original recorder navigation. No second catalog, readiness
planner, credential store, operation registry or runtime is introduced.

### 3.2 进程组合能力决定页面呈现

同一个前端可以由本地 `AllInOne` 或云端拆分的 `Control` 提供，但不能把当前
origin 无法到达的页面显示成可用后再以 `404 Not Found` 失败。前端只读取
`ConfigCapabilitiesView.surfaces`：

| 组合事实 | 呈现结果 |
|---|---|
| `managed_runtime=true` | 当前 origin 本地挂载或通过已声明的 hosted facade 到达 canonical Coordinator；显示 Sessions、Environments、Deployments、Skills、Memory、Vaults、协议、A2A 和运行助手 |
| `managed_runtime=false` | 当前 origin 没有 canonical Managed runtime 路由；仅保留 Agent/模型配置页面，旧深链接回到 Workspace 概览 |
| `access_management=true` | 显示当前进程拥有的 Access/token 管理页 |
| `access_management=false` | 隐藏 Access；远端 IAM 的账号/成员管理回到套件入口 |

侧栏、命令面板、模型与凭证页、浮动助手和直接路由共用这一份判定，不允许分别维护
页面清单。Cloud HostedRun/Flow 不是 `/v1/sessions` 的兼容实现；hosted facade
只能把 Awaken 导出的运行时 route profile 转发到 canonical Coordinator，不能增加
翻译代理或第二套资源 API。进程本地 mount 与 origin 可达性是两个事实，前者不能
再被用作后者的替代判定。

运行时 route profile 只从 `ROUTE_POLICIES` 中保存的 canonical flat matcher 导出。
每个 matcher 同时生成 flat 路径和
`/v1/workspaces/{workspace_id}/...` 显式 Workspace wrapper；已有参数必须保留，
例如 Environment work 导出包含 `workspace_id` 与 `environment_id` 的双参数模板。
Cloud 只编译这些 matcher，不维护 Workspace 路径清单。

### 3.3 Agent 编辑器：工作在中间，能力在侧边，配置在深处

```text
┌ 标题 · 状态 · 还差 N 项 ─────────────── [试运行] [发布] ┐
│ 主区                              │ 这个 Agent 使用          │
│  指令（名称、指令、描述）         │  模型        已连接      │
│  试运行任务                       │  工具        2 个        │
│  高级 ▸ 编排 · 插件配置 ·         │  MCP 服务器  需要处理    │
│         原始配置 · 发布对比       │  技能 · 记忆与文件 ·     │
│                                   │  运行环境 · 所需密钥     │
└───────────────────────────────────┴──────────────────────────┘
```

- 不再有 Describe / Configure / Test / Review 模式，也不再有分区标签页。
- 上下文面板（`AgentContextPanel`）每行显示当前值和状态。状态词与 Flow 一致：
  已连接 / 需要处理 / 未连接；计数类行只显示数量。需要处理的行排在最前并高亮，
  标题下方写“还差 N 项”。
- 点开一行打开非模态抽屉，就地编辑同一份草稿；抽屉内容保持挂载，关闭不丢
  未应用的输入。字段定位（搜索、校验问题、深链 `section=`）打开对应抽屉并聚焦。
- 上下文容器复用 `@awaken/ui` 的 `Panel` 外观；领域只保留行顺序、状态、布局与
  抽屉语义，不复制容器的底色、边框或圆角。非模态且保留未应用输入的抽屉不改为
  会卸载输入或阻塞其他操作的模态容器。
- “运行环境”和“所需密钥”是本次运行的选择，用于试运行和发布并运行；Agent 配置
  没有默认运行环境字段，前端不伪造一个。
- 页首只有两个按钮：试运行打开唯一的运行对话框（草稿试运行 / 已发布版本 /
  版本对比 / 发布并运行）；发布沿用“保存 → 检查 → 显示差异 → 发布”。有未保存
  修改时，状态区提供“保存草稿”文字操作。
- “高级”是唯一的深层入口：编排与子 Agent、插件配置、原始配置、发布对比（含
  检查草稿、校验问题、发布快照与版本历史）。
- 草稿试运行使用 `preview-` 前缀的临时 Agent；“会话”列表用“草稿试运行”筛选
  找到这些会话，这是对已有会话列表的筛选，不新增会话类型。

### 3.4 合并后的页面

- **模型与凭证**（BYOK；托管时显示为“模型”）：先“已连接的供应商”（主要操作是添加
  模型访问），再“可用模型”目录，最后一个“高级”：凭证来源与 Claude Code 设置令牌
  （原隐藏的 `/credentials` 页）、运行时与 harness 集成（原设置页）。Agent 编辑器里的
  模型抽屉复用同一页面，但不显示“高级”。
- **开发集成**：沿用 `/w/:ws/protocols` 的唯一页面。按客户端用途选择服务端 SDK、AI SDK、
  AG-UI、A2A 或 MCP 导出；接入说明、完整代码与凭据入口在同一页，真实试跑进入既有 Agent
  测试工作台。A2A Agent Card 仍复用原检查组件。
- **会话详情**：三个标签：对话、产物（输出与输入文件）、追踪（活动，以及冻结的配置和
  集成）。“结果与用量”是唯一的侧边视图。旧的 `view=inputs|configuration|integrations`
  链接落到对应标签并展开该节。
- **新建会话**：只问 Agent 和任务（任务作为首条消息，随创建请求以 `initial_events`
  原子提交）；运行环境、标题、运行时密钥和临时 MCP 在“更多选项”里。

#### 会话无新活动时的反馈

`Transcript` 继续复用 `useSessionLog` 的聚合、已提交事件、实时预览、错误与输入
准入；不新增执行状态、Worker 在线状态或故障仓储。原历史与预览连续 30 秒没有
新观察且任务仍活动时，显示“尚未观察到新活动”和原历史的读取重试。这个浏览器
观察时间只用于提示，不证明任务停止、无人认领或可以重复发送；已有审批等待、
读取失败、提交失败和终态优先呈现各自的原有状态。新事件、预览或生命周期变化
重置提示，离开页面结束计时；刷新提示只读取原 Session，不创建消息或 Run。

长等时复用同一 `session-execution-evidence` 查询取得原主 Thread 的唯一 `Running`
Run；尚无已提交 Run 时，使用同次观察里原 Root 仍活动的唯一具名主 Thread
准入回执坐标（`primary_activity_run_id`）。该可选字段仅随 `include_inspection`
投影，缺失、历史不完整、回执已退役、子 Thread 或多候选均不推断 Run，也不补造
`Running` 状态。再读取原 Workspace/Session/Run 地址下的 Dispatch 观察，仍由
原 membership Owner 授权。只显示 Owner 返回
的阶段与安全兼容性原因，不在浏览器重算 Worker 准入；兼容数不等于已经认领或
执行成功。Run 或作用域变化清除旧诊断；缺少观察或旧部署未提供详情时明确保留
未知，读取失败只重读原地址。修复链接回到原 Models/Environments 页面，不自动
改变运行配置或重发任务。进度与兼容性说明作为状态公告放在原聊天
视口的当前轮次末端，复用其滚动与跟随行为；修复入口不被固定输入框遮挡，也不
成为 Agent 回答或另一套滚动区域。

Snapshot 的默认 Local 浏览器分区保留 Send 前的原 File、不可变内容、来源链接和
草稿断言；物理只读 File 的执行、后续轮次与解绑历史由同一原测试在 Namespace
分区完整执行。`check-all.sh` 的 frontend 组复用原 Playwright runner 显式选择
Snapshot 与既有 readonly File 两个用例；不把 Local/Workdir 当作只读隔离保证。

首用仍只有 `setup-journey.ts` 的清单和 Overview 的服务端事实投影。Quickstart
保留深链接及同一创作入口，不重新进入侧栏，也不把 Flow 的业务成果、Cloud 的
账户供给或浏览器访问记作 Native 的已完成步骤。共同术语直接修正各领域原语言
目录；键与占位符由既有目录检查负责，状态词语义由 `i18n.test.ts` 固定。

可选 Dashboard、Audit、Dataset 和 Eval 路径沿用原 `useGate` 的真实探测和授权。
可用时保留该次响应的可展开 JSON 检查；缺失不伪造数据，拒绝或读取失败提供同一
地址的只读重试。UI 不另做权限判断或读取凭据，也不把旧缓存显示为本次成功。

### 3.5 开发集成保留同一执行上下文

开发集成只组织说明、代码和导航。Control 继续拥有 Agent/Environment 版本；Coordinator
继续拥有 Session/Run、应用令牌和回执；资源与凭据仍由原 Resources/Vault 权威管理。
页面不签发新的服务密钥，不在浏览器保存服务密钥，也不创建另一套连接配置或运行记录。

进入时保留 Workspace、Agent、已发布版本和 Environment。协议深链展开对应说明，切换
接入方式保留这些坐标。服务端 SDK 与 UI 协议示例从同一代码模板所有者生成：先创建或选择
Managed Session，再签发绑定该 Session 的短期令牌，最后读取原历史并发送消息。
示例应包含安装、环境变量、调用和停止步骤；临时预览不可被当作已发布的应用配置。

协议选择继续由原 URL 锚点拥有；修改 Agent、版本、环境以及自动选择已发布版本时，
必须保留该锚点与其他上下文。页面复用 `sdk-examples.ts` 的唯一模板，明确区分
所有应用协议共用的可信后端 Session 初始化，以及 AI SDK、AG-UI 等各自的原生客户端。
安装命令、`.env`、文件名、运行命令、预期输出和排错按所选协议同步呈现，并可下载
为同一指南的 Markdown 投影；不添加第二套服务、授权入口或示例运行记录。
已有协议目录、SDK 依赖声明、应用令牌契约和版本测试工作台保持权威。
安装与客户端代码的新增说明不授予执行权限；浏览指南、切换协议、复制或下载不创建 Session。

Agent 编辑器直接链接到同一开发集成指南。现有版本历史提供已发布版本，既有运行选项
提供 Environment；链接不把未保存草稿当作发布版。没有已发布版本时可阅读指南，但需
先完成发布再接入。集成 Prompt 是该协议、公开坐标、安装依赖与验收要求的只读投影，
可交给编码 Agent；它不包含实际凭据，也不创建另一套会话映射或应用授权服务。

网站中的安装和客户端代码消费同一指南的构建导出。`web/scripts/export-integration-guides.mjs`
加载原语言目录，调用同一生成器并输出文件／源输入哈希；网站导入先验证完整的协议与
语言集合及每个文件哈希，再投影到已有文档。网站不维护第二份可执行示例模板。

“验证这个版本”只打开既有已发布版本测试工作台并预选协议、版本及环境，不隐式启动运行。
缺少凭据或配置时就地给出原权威入口，返回仍保留上下文。测试页可跳回相同集成说明。
令牌到期时重新授权原 Session/外部 Thread 绑定；并发请求共用一次续期，迟到响应不能
改变另一 Session 的访问身份。历史读取失败保留已有对话并提供只读重试；未知提交结果先
读取原 Session 历史，显式重试保留原消息 ID／Run ID，新输入继续保留为草稿。

停止先通过相应协议的既有 DELETE 命令取得回执，再关闭 SDK 的本地流。拒绝、断网或
未知结果保留执行观察和原输入；协议切换不能另建 Session 或绕过未完成的工具决定。
具体应用认证与控制语义委托 [Application authentication](../application-authentication.md)。

Skill 目录与 Agent 绑定选择器复用同一个读取工厂：请求路径和缓存身份同时冻结到实际
Workspace，并沿既有分页读取完成目录。切换 Workspace 会关闭原编辑面板；迟到的保存
回执只刷新原目录。编辑先读取版本元数据，再按该不可变版本加载内容；不得并行读取两次
`latest`，也不得把其他版本的文件缓存在旧版本坐标下。保存继续使用原 Skills API 与
`If-Match`，不新增浏览器持久化草稿或发布权威。

## 4. 路由和寻址

| 用途 | 路径 | Workspace 来源 |
|---|---|---|
| Anthropic SDK 兼容 | `/v1/agents`, `/v1/sessions`, ... | 已验证 token/login，或本地默认 Workspace |
| 显式管理 | `/v1/workspaces/{workspace_id}/agents`, ... | 路径 Workspace，必须与认证权限一致 |
| 配置面 | `/v1/config/...` 或 Workspace 显式路径 | 同一 Workspace 上下文 |

禁止新增：

- `/projects/{project_id}/v1/...`；
- `project_id` 请求字段或持久化列；
- Project-bound API key；
- 通过“默认 Project”模拟 Workspace；
- 从资源 ID 反推或猜测 Workspace。

## 5. 资源与授权正交

```text
request
  |
  v
AuthN / API-key validation
  | principal + credential attributes
  v
PEP ---------------------> PDP / PIP
  |                         policy decision
  | trusted WorkspaceId + typed operation
  v
Application service
  |
  v
Workspace-scoped repository
  |-- ownership partition
  |-- lifecycle / CAS
  |-- immutable config history
  |-- references / reclamation fence
  `-- no principal, role, token, policy, Org, Project, WorkUnit
```

UI 只根据能力结果显示、禁用或解释操作；它不是授权边界。服务端 PEP 必须对
每次请求重新执行判断。资源返回 404 的跨 Workspace 访问不能因 owner 缓存丢失
而退化为可读；仓储查询始终包含 Workspace 分区。

## 6. 页面与资源生命周期

| Surface | Authoring | Runtime use | Terminal handling |
|---|---|---|---|
| Agents | Workspace 内 draft/update/publish/version | Session 引用已发布配置 | archive 阻止新 Session，历史保留 |
| Sessions | 选择 Agent 和临时输入 | 使用冻结配置；事件是提交事实投影 | archive/delete 释放绑定和沙箱 |
| Files | 上传不可变内容 | Agent 或 Session 可绑定；内容 ID 固定 | 逻辑删除后按引用安全回收 |
| Memory stores | 发布行为配置版本 | Session 固定配置版本，内容保持可变 | deny/archive/delete 后提取 fail closed |
| Repositories | 保存地址、凭证引用和 clone 策略 | 每次 Session/Run clone 当时远端状态 | 释放时按策略写回/丢弃，不 pin commit |
| Skills | 发布二进制安全 bundle 版本 | Session 固定版本并只读物化 | 旧版本按存活引用保留 |
| Vaults/Credentials | Workspace 内写入，读回脱敏 | PEP 后由 host/egress 注入 | revoke/archive 立即阻止新使用 |

File 可以作为 Agent 默认输入，也可以在 Session 创建或允许的运行阶段临时绑定。
Agent 只 pin File 身份/配置；不可变 File 的内容 ID 本身就是内容版本。Memory 和
Repository 是可变资源，只 pin 它们的配置版本，不 pin 内部内容或 commit。

## 7. 前端工程约束

- OpenAPI/codegen 是 wire 类型单一来源；禁止手写另一套 Project DTO。
- `paths.ts` 是导航和路由 SSOT；路径参数只有 Workspace 和资源 ID。
- 单一 fetch/SDK 出口附加认证信息；业务组件不解析 token 或实现权限规则。
- append-only 事件 reducer 只投影已提交事实。
- secret 创建只显示一次；列表、详情、日志和 telemetry 永不回显明文。
- capability/authorization 结果用于 UX，服务端拒绝仍是最终事实。
- `byok_enabled=false` 时隐藏推理凭证、Provider 连接和网络路由细节；直接访问旧
  凭证 URL 回到 Models，不形成第二套 Hosted 凭证页面。
- Workspace 标题只显示人类可读标签或有界缩略值；完整 opaque id 仅保留在
  `title`/诊断上下文中。侧栏在所有断点禁止横向滚动。
- 未提供的后端能力以明确 capability gate 展示，不发明占位领域对象。
- Agent 编辑器是单页（见 §3.3）。自然语言起草由 Quickstart 的描述框和全局
  控制台助手承担；助手在编辑器路由上以当前 Agent 为目标，修复请求也交给它。
  `view` 只表达显示意图：`test` 打开运行对话框，`review` 打开“高级 → 发布对比”。
  Control-only 保留手工编辑，不挂载运行助手。成功且已提交的 authoring 工具结果
  才提供草稿审阅入口；卡片、编辑器和人工修改合并共用一个配置读取缓存，不能用
  工具发起事件宣称草稿已经完成，也不隐式发布。
- 可选的托管套件入口只读取 Foundation `SuiteNavigation`；产品 Shell 不推导
  Cloud 域名、不读取 sibling 产品拓扑，也不复制 Cloud 的 Products/Billing 页面。
  直接访问的当前 URL 只通过 Foundation 生成的规则作为 opaque continuation
  交回 Hub；Awaken 不校验或持久化它，也不据此构造 OAuth/Workspace 路由。
- Console 产物格式由前端仓库拥有。CLI 使用同一 UI 提交发布的
  `awaken-ui-artifact` Rust 读取器，绑定 `agents` profile、生成的 API 契约
  和完整静态资源，在同一次构建中嵌入 manifest 与资源；来源提交由发布
  记录证明，而不是另建 Foundation 或浏览器端的 manifest 权威。

## 8. 验收条件

1. 代码和 schema 不含 awaken Project 类型、`project_id` 或 Project 路由。
2. 裸 Managed Agents SDK 路径与显式 Workspace 路径访问同一聚合。
3. 跨 Workspace 读写、版本查询、归档、挂载和回收全部 fail closed。
4. 无登录单机模式使用默认 Organization/Workspace，并隐藏 Organization。
5. 云端登录、本地无登录和高级自定义 IAM 共用相同资源服务与 Workspace 仓储。
6. flow Project 只在 flow 内出现；ACL/adapter 投影后 awaken 请求不携带 Project。
7. UI、API、ADR 和代码使用一致的 Workspace 术语。

权威边界见：

- `docs/adr/0048-iam-host-adoption-org-workspace-path-alignment-and-a2a-carve-out.md`
- `docs/adr/0061-selectable-identity-and-platform-managed-resource-scopes.md`
- `docs/adr/0062-published-inference-access-and-runtime-credential-injection.md`
- `docs/adr/0063-resource-input-identity-configuration-pinning-and-lifecycle.md`
- `docs/design/resources-memory-files-skills.md`

## MCP Server Configuration And Vault Views

The protocol guide distinguishes Awaken's optional inbound MCP export from
outbound MCP connections used by Agents. The export requires the dedicated
bearer provided by the deployment's typed `mcp_bearer_token` configuration; a
Cloud Developer Key or external-server Vault credential is not a substitute.
Hosted users request export availability and its credential from the deployment
administrator rather than reconfiguring or restarting a local process. Without
that configured export, the endpoint is not mounted. The external-connections
link is labeled as such and continues to use the existing MCP catalog below.

`/w/:ws/mcp` manages backend-owned MCP definitions and default account selections.
Cloud presets and local HTTP/Sandbox-stdio definitions share one catalog view;
the frontend has no default-address registry. The existing Agent inventory is a
read-only usage view, preserving separate Agent/account bindings instead of
collapsing them by display name and URL. HTTP connection checks display the
actual account, location, timestamp and discovered tools. Model-based debugging
uses an isolated ordinary Agent publication and the shared Session transcript,
including MCP approval and cancellation. It has no separate pending state owner.

An explicitly shared Objects design request may seed the public endpoint in
the existing new-server form. It never replaces an edited definition, selects
an account, copies a credential, saves configuration or starts a Session.
The user still names, reviews and saves the connection, then checks the actual
account before starting authoring. A saved endpoint match reuses its existing
catalog row; ambiguous matches still require a human choice.

Vault pages offer container and MCP-target grouping over the same records.
`Vault.type` remains the official resource discriminator; credential auth types
and source purposes carry extensibility. Names cannot filter allowed auth types.
Agent catalog selection reuses ToolSet reconciliation, keeps shared account
pinning opt-in, and passes default Vaults to the reviewed first-run request.

MCP UI/UX acceptance extends `web/e2e/mcp-config.spec.ts`; its cause/effect
comments own the decision rules. The same production backend and real MCP
fixture exercise account selection, configuration conflicts, retries, denial,
Session identity reuse, and new-Agent first-run identity. Fault-injected HTTP
responses verify UI recovery without claiming real external-service outages.
The existing fixture can instead use DeepSeek with `AWAKEN_UIUX_LIVE=1` and
`DEEPSEEK_API_KEY`; missing live credentials fail, and traces are disabled to
keep provider ingress secrets out of recorded requests.

Vault credential forms submit the standard `auth` union, clear secret drafts
on auth-type changes and dismissal, and never reuse an invisible prior token.

Presentation uses shared `ui-stack`, focus-managed Dialog/Confirm and unsaved
navigation guards. Long URLs wrap, discovery schemas scroll locally, server
search filters existing backend rows, and status/errors are announced. A pending
inspection or debug operation freezes account selection; changing identity
clears previous inspection evidence. The shared chat renders messages, results
and actionable approvals; internal spans/usage receipts remain in Session Trace
instead of appearing as raw protocol names or stale approval warnings. Failed writes preserve the draft and expose
revision reload inside the dialog. Saving a new Agent retains its first-run
Vault selection while switching to another Agent resets that transient state.

Run `pnpm -C web test:ux:mcp`; set `AWAKEN_UIUX_BROWSERS` to a comma-separated
list of `chromium,firefox,webkit` for the engine matrix. Phone/tablet/desktop and
reflow-width cases cover Chinese/English, dark/light, focus containment, touch
controls and WCAG A/AA automated checks. This does not replace physical-device,
manual screen-reader or representative-user studies.


Real Orca acceptance reuses that same browser fixture through
`web/e2e/run-orca.py` (`pnpm -C web test:ux:orca`). The Linux runner creates a
private Xvfb display, D-Bus session, settings profile and Speech Dispatcher
instance. It captures actual Orca utterances from a terminal to avoid buffered
log false negatives, plus espeak-ng PCM through an ALSA file sink. The WAV
container preserves those captured samples. Missing reader/synthesizer, failed
browser assertions or empty audio reject acceptance; no speech mock is used.
The operator's screen-reader setting is checked before and after execution.

Account selectors expose their selected account through a description derived
from the same backend choice; the loading/error/selected state has one live
announcement owner. Session Vault selection is a native fieldset with a legend,
so its per-Session scope is spoken when entering the group. Default selection
buttons describe their effect on newly added bindings. The presentation locale
also sets document `lang`, rather than leaving Chinese content marked English.
Orca-specific decision rules remain beside the corresponding browser tests.
Managed SSE uses the existing API header/identity owner through the EventSource
client, so beta headers are present and a polling response cannot hide a rejected
live subscription. Same-origin and redirect guards bound credential delivery;
401 uses the shared authentication boundary, and unmount aborts the connection.
The same SessionLog subscription opts into `event_deltas[]=agent.message` and
passes volatile frames through the existing managed-session preview reducer.
Transcript displays this text while the authoritative presentation is active;
it does not enter committed history, enable commands, or expose a Copy response action.
The matching committed event replaces the preview once. Reconnect, route change,
terminal/error boundaries, or a damaged history projection clear or hide it.
Thinking content is not requested or displayed. No timer replays a finished
response as if it were a live model stream.
The shared Composer owns input padding, bounded growth, footer hints and action
geometry; the Console only positions it. Retired product grid/input/button
overrides are removed. ChatMessageList alone preserves follow/read position on
both content and viewport changes, with native scrolling and its original Latest
action. Narrow Session navigation wraps only when needed rather than reserving
a separate inspection row. Recording retains native scrollbars and the single
component focus ring.
This automation verifies reader output and synthesis, not human listening quality
or participant comprehension; physical-phone and participant tasks need actual
external devices/people and remain separately recorded acceptance evidence.

### Non-modal authoring and configuration layers

Assistant 对 Agent 的修改沿原 VersionedDraft/CAS 与审计命令保存为草稿，
尚未发布。发布比较在原 `useAgentDraftReview` 中保留收到前的本地值与操作后读取的
已保存草稿作为只读对照；`cfg` 仍是唯一可编辑对象。用户可逐项恢复先前值或
采用读取到的草稿值，取舍只形成同一份本地未保存编辑，最后经原完整保存、校验
与发布确认。这里不宣称“写入草稿前逐项批准”，也不增加候选草稿或审批存储。

模型、工具与数组按完整字段取舍，`plugins` 与 `plugin_config` 共同取舍，
避免拼出半个联合类型或失配的插件清单。取舍不回退已观察的草稿 generation；
第二轮助手写入、保存迟到回执与跨 Agent/Workspace 的响应沿原编辑序号与作用域
栅栏处理。资源绑定由原 `useAgentResourceDraft` 审阅与保存，不混入配置字段的
假选择框，也不改变其独立修订检查。

内部刷新事件必须携带同一 Workspace 与 Agent 身份，缺失或外部作用域在读取前
拒绝。事件的路径只说明关联字段，不证明完整读取快照中的每个差异都是该工具
所写；未关联的人工差异仍标为本地编辑，缺少路径时明确为未知归因的快照对比。
事件没有精确保存 generation，故不把刷新序号当服务端版本：技术详情展示原读取
草稿的 generation，取舍和最终保存仍沿既有 CAS，不虚构精确工具修订。
所有已成功载入的现有 Agent 均可在原发布比较中重新读取已保存草稿，不要求先有
助手事件；新建或尚未载入的 Agent 禁用此入口。并发保存冲突后，入口复用同一作用域读取与
三方合并，保留本地人工取舍并取得真实版本，不伪造新的助手事件或自动重发写命令。

The ContextDrawer is a thin adapter over the existing shared Drawer in retained,
non-modal mode. Its local portal container keeps field search and issue focus in
the original editor DOM scope; the shared headless owner alone handles Escape,
focus restoration and the one retained child tree. The shell body and main region must not
create stacking contexts below the header: otherwise a retained Assistant panel
covers a configuration/run drawer despite its own higher layer. Drawers remain
above ordinary chrome while shared modal overlays retain their original layer.
Configuration Drawers, the trial-run Drawer and setting search share the
surface-owned explicit focus destination. A refused preview that opens an exact
configuration field therefore restores that field after the run Drawer closes;
an ordinary close without a field intent still restores its original opener.
No product timer or second focus controller participates. Tool catalog
owner/readiness stay visible; the complete
description uses an explicit details disclosure, never a hover expansion that
moves another checkbox between pointer move and click.
Escape dismisses only the focused non-modal surface; closing a run drawer must
not also hide the retained authoring conversation or discard its unsent input.
The compact Assistant keeps the current page visible after a conversation starts;
its existing suggested questions remain available through a disclosure in the
same Session.
The same retained Assistant reserves task space on every supported Workspace
page, including credential management. Wide layouts place the panes side by
side; narrow/RTL layouts reserve a bounded lower pane while the task's original
scroll container stays operable above it. Only a rendered open copilot reserves
space; the dedicated Assistant page, embedded and unsupported views do not.
One shell-owned geometry replaces per-editor margins and obsolete button gutters.

Current tool approval uses the same captured Native request as the selected
Run's evidence read. Ordinary viewer progress keeps its original read selection;
privileged review denial does not remove that progress. Historical tool input
cannot supply the pending proposal. Missing review disables Allow while an
authorized, positively identified current request can still be explicitly
refused. Agent-authored ACP descriptions and remembered option scopes are named
as such; generic captured JSON is displayed as exact text.

The original Session Events mutation owns an unconfirmed tool response. It
retains its complete original body, scope and idempotency header in its existing
mutation variables, locks notes and both decisions, and offers only an explicit
retry of that same request. New read data, another Await or another displayed
Session cannot replace or settle it. A decoded official HTTP acknowledgement
closes that transport identity before history reconciliation; a later projection
failure still blocks input but is not an unknown command receipt. No extra route
blocker or persistent receipt store is installed by each Session-log hook.
Its memory-bound retry identity ends on actual owner unmount/reload; the notice
asks the operator to keep the conversation open instead of claiming durable
browser recovery.

Tool-picker descriptions stay compact during pointer and keyboard interaction. Full metadata remains in the accessible label and a native text tooltip. Reading an explanation must not move another permission control or change any policy.

Agent File upload receipts replace only the still-current logical File binding through the existing resource-draft owner. They preserve concurrent edits, existing or explicit mount paths, and newer selections. An untouched new File placeholder is named from its acknowledged filename inside the advertised directory through the existing default-binding factory. A target change or unmount rejects late updates before query-cache or feedback publication; Files owns any already-created blob, independently of its attachment.

Every trusted-backend SDK example shares the same explicit Awaken URL and service-key guards; the SDK supplier's ambient key and default endpoint are never a fallback. The one-shot examples disable implicit SDK write retries and print an acknowledged Session's absolute Console link before sending its first task, so an unconfirmed message can be inspected without creating another Session. Application-level renewal retains its original protocol identity and recovery owner.


### 3.6 对话中的资料与历史引用

当前 Session 是临时资料的关联边界。输入框的共享 leadingActions 放置唯一的
“添加到对话”加号；资源卡片、详情和恢复提示沿用唯一的 SessionInputs。
旧的资料入口回到对话查看和修改输入，Artifacts 只显示产出，复用同一个分页 Files 读取器。
用户多选、拖放或粘贴文件后，调用既有 Files 上传和 Session File
item 命令；不改变 Agent 默认配置，不在浏览器建立另一份资源授权状态。

发送沿用正式 Managed `user.message`：用户文本保持原字节，支持的文件通过原
Document/Image File source 引用；其余资源通过只读的 plain-text Document 记录
本次明确选择的资源引用。默认资源及派生的 Skill/插件上下文不复制进用户消息；
发送后清空本轮选择，既有关联仍保留，下一轮不重复追加文件正文。
同一个受 principal/Workspace/Session 限定的草稿拥有者保存未发送文本和附件身份，
刷新恢复它们；保存的只是展示引用，不含文件字节、凭据或执行授权。
引用记录是用户消息的一部分，表达提交时的选择，
不充当实际工具读取或执行结果证明。历史消息展示原消息中的引用，后续解除关联
不改写历史。资料准备与并发校验仍由原 Session/Run 边界决定。

引用历史对话只读取当前 Workspace 中原接口允许访问的已提交 user/agent 消息。
用户预览并选择消息后，创建带源 Session、消息身份和时间的不可变只读 File，复用
既有 Files 存储和关联机制；不复制工具输入输出、隐藏推理、系统指令或redacted内容。
引用是选择时的快照，不自动同步原对话。页面明确该快照作为当前 Workspace 文件
保存；取消选择不创建 File，上传结果不确定时先查原记录，不自动重复上传。

上传/关联中保留草稿；失败保留原 File 身份用于显式恢复；服务端已接受而响应丢失
时读取原绑定，不新建替代资源。受限 Session 根据服务端 mutations 显示可用入口，
不会通过选择器绕过受控工作或 Skill/MCP 的冻结配置。
