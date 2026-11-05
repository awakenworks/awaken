# Awaken 独立使用教程

本系列从本机已授权的控制台开始，使用真实 DeepSeek 模型和虚构酒店费用样例。
不依赖 Awaken Cloud；不提交报销、不执行付款。英文界面配中文讲解字幕，先交付字幕审片版。
此主线的分组、顺序以 `catalog.mjs` 为准；完成影片通过原有统一审片目录交付，旧版通过不能替代新版验收。

## 开始之前

安装与你的操作系统对应的 Awaken 二进制和执行工具，保留同一安装的数据目录。
新安装先执行一次显式初始化，再正常启动：

```bash
awaken database migrate --initialize-installation --initialization-reference first-local-install
awaken
```

打开终端给出的 Console 地址。首次浏览器授权使用启动时的一次性 Setup 交接；
不要把 Setup 值、模型供应商 Key 或应用 Key 发到聊天、放进前端源码或录屏。
初始化仅用于新安装，重启已有安装直接运行 `awaken`。需要自定义路径时，两次命令使用同一 `--config`。
本次录像从授权后的页面开始，初始化命令写在这里，不声称影片录下了安装过程。

## 学习路径

1. **独立入门。** 连接 BYOK 模型，理解供应商 Key 的作用；随后用一句话创建费用审核 Agent，
   在镜头中上传 `travel-policy.txt`，试跑一晚 USD210 的住宿费。检查条款 STAY-180 与 USD30 超额。
2. **创作与验证。** 从已有费用审核草稿开始，要求结论更简短；看到旧试跑过期后，
   用相同输入重新验证，审阅改动，再发布被检查过的版本。
3. **配置与排错。** 从已保存的 Agent 开始，按需查看模型访问来源、工具、只读文件、路径和子 Agent 设置。
   这个案例仅有读取权限；实际 Run 诊断与更复杂工具问题留在相应进阶资料中。
4. **开发接入与恢复。** 从已发布的费用 Agent 和私密保存的应用 Key 开始，实际执行页面给出的官方 SDK 示例，
   打开同一 Session 查看结果，再撤销 Key 并验证拒绝。最后演示本地服务真正重启后，在原任务继续提问。

每集都有独立的起点说明。后续集预先准备的 Agent 和文件会明确说明，不伪装成本集自动创建。
真实生成、试跑、上传与重启在影片中的可见操作及回执中核对；不要用“模型已连接”代替“任务已完成”。

## 跟做样例

政策文件：

```text
Fictional training policy
Clause STAY-180: Compare the full submitted hotel amount, including taxes and fees, with USD 180 per night.
No city, receipt or tax breakdown is needed for this total-amount check.
Flag over-cap claims for human review and state the overage. Cite the clause.
```

创作、测试和修改分别用短句：

```text
Create a hotel expense checker. Use an attached policy and the amount I type; flag overages for me to review.
Check this hotel total: USD 210 for one night, including taxes and fees.
Change this Agent: use four short labeled lines: clause, nightly cap, overage, human review. Keep other settings unchanged.
```

练习：将住宿费换为 USD170，确认不再判为超额。修改政策或指令后，重新试跑；
观察旧结果失效提示。文件说明使用当前输入路径，不把单次 Session 的路径写成永久地址。对话修改后再次通过原设置核对模型与只读工具，不因作者回复声称只读就直接发布。发布前检查文件、权限、模型及版本，应用端使用页面生成的精确版本示例。

## 凭据步骤

供应商 Key 从供应商账户获取，在 Models → Add model access 的只写表单中提交。
录像不包含实际 Key 输入，后续展示保存的凭据来源和真实模型发现。
应用调用使用单独的 Workspace 服务 Key，在应用访问页创建并保存在后端环境变量中；
一次性显示页不进入录像，示例调用和撤销验证都是真实请求。教程采用验收用 Workspace 管理角色，
生产环境应按后端实际操作授予所需角色，不把管理 Key 放进浏览器。

## 现有视频如何扩成完整课程

现有 Memory、Skill、账户 MCP、工具审批、读写边界、定时任务和多 Agent 影片按能力分组，
作为主线后的选学资料。它们保留原选题与执行断言，需用最新 UI 重录、复核字幕和实际画面后发布。
客户邮件、API 兼容性等旧案例用于展示不同行业任务，不与本系列重复充当首次使用步骤。

Workforce 单独组成“持续交付”课程：选择方案与配置 → 自然语言创作 Workflow →
创建独立 Issue 或流程工作 → 审批与异常修复 → 验收结果 → Automation 持续运行。
复用 Workforce 原有 `e2e/record/scenarios.ts` 和 `docs/product-video-catalog.md`，不建立第二套成功标准。
Connector 创作、真实外部授权、软件开发及 Review/Merge 分专题教学；外部 CI 或注册限制仍需保留，
不能把本系列的独立 Agents 验收当成这些场景已经完成的证据。

## 每集交付和检查

每集 MP4 配有 SRT、VTT、首尾封面与录制回执。采用同一录制器的逐字输入、平滑鼠标和真实流式响应。
去除无内容等待时保留实际响应增长，不改写模型结论。字幕、按钮、字段、政策文件与最终结果必须看得清。
当前录像为本地源码预览，不等同于 Windows、Cloud、多租户或生产部署验收；配音可在审片通过后添加。
