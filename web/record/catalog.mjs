// Publication authority for the two different artifacts in this directory.
// Marketing stories must make sense to a first-time viewer. Proof cases may be
// technically important, but run without video until they have a human outcome
// strong enough to earn a place in the public series.

export const MARKETING_STORIES = [
  "00-awaken-agents-overview",
  "02-build-agent",
  "03-connect-anthropic-sdk",
  "04-human-controlled-action",
  "05-survive-restart",
  "06-scheduled-operation",
  "07-control-session",
  "08-durable-memory",
  "09-read-before-write",
  "10-release-control-skill",
  "11-account-bound-mcp-read",
  "12-coordinate-specialists",
  "13-create-agent-conversation",
  "14-standalone-model-access",
  "15-policy-agent-from-conversation",
  "16-refine-test-publish",
  "17-inspect-agent-configuration",
  "18-backend-sdk-and-revocation",
  "19-resume-local-session",
  "20-build-call-controlled-agent",
  "21-conversation-materials",
  "22-connect-frontend-and-sdk",
  "23-export-agent-as-mcp-server",
  "24-embedded-rust-sdk",
];

// Only these stories contact an operator-authorized external model provider.
// Controlled tool/restart fixtures remain explicitly disclosed by their stories.
export const LIVE_PROVIDER_STORIES = Object.freeze([
  "00-awaken-agents-overview",
  "02-build-agent",
  "03-connect-anthropic-sdk",
  "06-scheduled-operation",
  "08-durable-memory",
  "09-read-before-write",
  "10-release-control-skill",
  "11-account-bound-mcp-read",
  "12-coordinate-specialists",
  "13-create-agent-conversation",
  "14-standalone-model-access",
  "15-policy-agent-from-conversation",
  "16-refine-test-publish",
  "17-inspect-agent-configuration",
  "18-backend-sdk-and-revocation",
  "19-resume-local-session",
  "20-build-call-controlled-agent",
  "21-conversation-materials",
  "22-connect-frontend-and-sdk",
]);

export const VALUE_STORIES = Object.freeze(["20-build-call-controlled-agent"]);

// Learning order references the publication authority above; it never owns
// alternate stories, media receipts, or product acceptance results.
export const TUTORIAL_GROUPS = Object.freeze([
  { id: "start", title: "独立入门", episodes: ["14-standalone-model-access", "15-policy-agent-from-conversation"] },
  { id: "iterate", title: "创作与验证", episodes: ["16-refine-test-publish"] },
  { id: "materials", title: "对话资料与引用", episodes: ["21-conversation-materials"] },
  { id: "inspect", title: "配置与排错", episodes: ["17-inspect-agent-configuration"] },
  { id: "develop", title: "开发接入与恢复", episodes: ["18-backend-sdk-and-revocation", "19-resume-local-session"] },
  {
    id: "integrate",
    title: "协议与 SDK 深度集成",
    episodes: [
      "22-connect-frontend-and-sdk",
      "23-export-agent-as-mcp-server",
      "24-embedded-rust-sdk",
    ],
  },
]);

export const ADVANCED_GROUPS = Object.freeze([
  { title: "权限与运行控制", episodes: ["04-human-controlled-action", "07-control-session", "09-read-before-write"] },
  { title: "知识与能力扩展", episodes: ["08-durable-memory", "10-release-control-skill", "11-account-bound-mcp-read"] },
  { title: "持续执行与协作", episodes: ["05-survive-restart", "06-scheduled-operation", "12-coordinate-specialists"] },
  { title: "其他独立业务案例", episodes: ["00-awaken-agents-overview", "02-build-agent", "03-connect-anthropic-sdk", "13-create-agent-conversation"] },
]);

// An explicit editorial release set consumes the same recording/inspection
// owners. The ordinary full-catalog gate is unchanged; a selected set cannot
// borrow its siblings' results or imply that the entire catalog was retaken.
export const RECORDING_COLLECTIONS = Object.freeze({
  standalone: Object.freeze([...VALUE_STORIES, ...TUTORIAL_GROUPS.flatMap(group => group.episodes)]),
  "conversation-inputs": Object.freeze(["21-conversation-materials"]),
  integration: Object.freeze([
    "22-connect-frontend-and-sdk",
    "23-export-agent-as-mcp-server",
    "24-embedded-rust-sdk",
  ]),
});

export function publicationStories(collection = "all") {
  if (collection === "all") return MARKETING_STORIES;
  if (!Object.hasOwn(RECORDING_COLLECTIONS, collection)) throw new Error(`unknown recording collection: ${collection}`);
  return RECORDING_COLLECTIONS[collection];
}

export const RECORDING_EDITION = "awaken-1.0";

const CHINESE_STORY_SET = new Set([
  "14-standalone-model-access",
  "15-policy-agent-from-conversation",
  "16-refine-test-publish",
  "17-inspect-agent-configuration",
  "18-backend-sdk-and-revocation",
  "19-resume-local-session",
  "20-build-call-controlled-agent",
  "21-conversation-materials",
  "22-connect-frontend-and-sdk",
  "23-export-agent-as-mcp-server",
  "24-embedded-rust-sdk",
]);

export function storyLocale(slug) {
  if (!MARKETING_STORIES.includes(slug)) throw new Error(`unknown marketing story: ${slug}`);
  return CHINESE_STORY_SET.has(slug) ? "zh" : "en";
}

/** One evidence classification for both visible copy and release receipts. */
export function recordingEvidence(slug, { replay = false, locale = storyLocale(slug) } = {}) {
  if (!MARKETING_STORIES.includes(slug)) throw new Error(`unknown marketing story: ${slug}`);
  const zh = locale === "zh";
  if (replay) {
    return {
      kind: "recorded_run_replay",
      label: zh ? "历史运行回放" : "Historical run replay",
    };
  }
  return LIVE_PROVIDER_STORIES.includes(slug)
    ? { kind: "live_model_demo", label: zh ? "真实模型演示" : "Live model demo" }
    : { kind: "controlled_model_demo", label: zh ? "受控模型演示" : "Controlled model demo" };
}

export const PRODUCT_PROOFS = [
  "01-connect-model",
  "03-tools-permissions",
  "04-resources-transparency",
  "05-ai-authoring",
  "06-ai-state-machine",
  "07-all-in-one-startup",
  "10-skill-optimized-agent",
  "11-resource-provenance",
  "13-managed-api-ingress",
  "14-session-control",
  "15-a2a-discovery",
  "16-access-boundary",
  "17-frontend-protocols",
  "18-mcp-server-export",
  "19-codex-acp-agent",
  "20-tool-presentation",
];

export const PROOF_REENTRY_RULE =
  "A proof returns to the marketing series only after it presents a consequential task, a useful deliverable, a human control point, and a complete handoff without invented biography.";
