// Deterministic source review for product videos. Each declared rule runs once
// against the current corpus and reports its actual result. Static source
// checks complement, but never replace, live recording, frame review or user testing.

import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { MARKETING_STORIES, PRODUCT_PROOFS } from "./catalog.mjs";
import { readStorySource } from "./support/story-source.mjs";
import { CAPTION_MAX_CPS, captionDuration } from "./support/video-quality.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const flowDir = resolve(here, "flows");
const proofDir = resolve(here, "proofs");
const flowNames = readdirSync(flowDir).filter((name) => name.endsWith(".mjs")).sort();
const flows = new Map(flowNames.map((name) => [name, readFileSync(resolve(flowDir, name), "utf8")]));
const stories = new Map([...flows.values()].map((source) => [source, readStorySource(source)]));
const proofs = new Map(PRODUCT_PROOFS.map((slug) => [`${slug}.mjs`, readFileSync(resolve(proofDir, `${slug}.mjs`), "utf8")]));
const harness = readFileSync(resolve(here, "harness.mjs"), "utf8");
const readme = readFileSync(resolve(here, "README.md"), "utf8");

const checks = [
  ["story order", () => eachFlow((name, source) => {
    // Definitions of reusable UI helpers are not executed before the story.
    // Check the filmed entry, rather than lexical order across the module.
    const run = source.slice(source.indexOf("export async function run"));
    const intro = run.indexOf("await intro(");
    const firstOperation = firstIndex(run, ["await click(", "await type(", "await say("]);
    assert.ok(intro >= 0 && intro < firstOperation, `${name}: explain intent/function before UI operations`);
  })],
  ["executable claim", () => eachFlow((name, source) => {
    assert.match(source, /await (?:checkpoint|runtimeCheckpoint)\(/, `${name}: add an observable checkpoint`);
    assert.match(source, /expect\(|waitForFunction\(/, `${name}: checkpoint must assert UI/API truth`);
  })],
  ["shareable payoff", () => eachFlow((name, source) => {
    assert.equal(matches(source, /await aha\(/g), 1, `${name}: land exactly one focused AHA`);
    const proof = Math.max(source.lastIndexOf("await checkpoint("), source.lastIndexOf("await runtimeCheckpoint("));
    assert.ok(source.lastIndexOf("await aha(") > proof, `${name}: AHA must follow proof`);
  })],
  ["no swallowed interaction", () => eachFlow((name, source) => {
    assert.doesNotMatch(source, /(?:click|fill|selectOption|waitFor)[^;\n]*\.catch\(/, `${name}: visible interaction failure is being swallowed`);
  })],
  ["intent and function copy", () => eachFlow((name, source) => {
    const intro = source.match(/await intro\(\s*"([^"]+)",\s*"([^"]+)"/s);
    assert.ok(intro, `${name}: intro needs literal intent and capability copy`);
    assert.ok(intro.slice(1).every(text => /\p{Script=Han}/u.test(text) ? [...text].length >= 12 : text.length >= 35), `${name}: intro is too vague`);
  })],
  ["first-viewer task stakes", () => eachFlow((name, source) => {
    const job = storyLiteral(source, "job");
    const stakes = storyLiteral(source, "stakes");
    const handoff = storyLiteral(source, "handoff");
    const intro = source.match(/await intro\(\s*"([^"]+)"/s)?.[1] ?? "";
    assert.ok(job.length >= 8, `${name}: name the concrete job, not a fictional person`);
    assert.ok(stakes.length >= 55, `${name}: state a consequential failure, not a generic benefit`);
    assert.ok(handoff.length >= 55, `${name}: state what the result enables and where human authority remains`);
    assert.ok(/\p{Script=Han}/u.test(intro) ? [...intro].length >= 14 : intro.length >= 55, `${name}: open with the job or risk instead of invented biography`);
    assert.doesNotMatch(intro, /\b(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)\b|\b\d{1,2}:\d{2}\b/i, `${name}: do not manufacture calendar pressure`);
  })],
  ["humanized story copy", () => eachFlow((name, source) => {
    const story = source.slice(source.indexOf("export const story"), source.indexOf("};", source.indexOf("export const story")) + 2);
    assert.doesNotMatch(story, /[—–]/, `${name}: story metadata contains an em or en dash`);
    assert.doesNotMatch(story, /\b(?:crucial|pivotal|showcase|delve|underscores?|not merely|not just)\b/i, `${name}: replace generic AI-style promotion with concrete facts`);
  })],
  ["caption readability", () => eachFlow((name, source) => {
    for (const text of literalCallArgs(source, ["say", "aha"])) {
      assert.ok([...text].length <= 100, `${name}: caption exceeds 100 characters: ${text}`);
      assert.ok(text.trim().split(/\s+/).length <= 12, `${name}: caption exceeds 12 words: ${text}`);
      assert.doesNotMatch(text, /[—–]/, `${name}: humanize audience copy without em or en dashes`);
    }
  })],
  ["brand close", () => {
    assert.match(harness, /Awaken Agents · work that can continue/);
    assert.match(harness, /showBrand\(activeStory\.aha, activeStory\.next_step\)/);
    assert.match(harness, /renderBrandMarkSvg\("agents", "on-dark"\)/);
    assert.doesNotMatch(harness, /data-silhouette=|data-role="decision"/);
    assert.match(harness, /cursor\.style\.opacity = "0"/);
    assert.match(harness, /cursor\.style\.opacity = "1"/);
    assert.doesNotMatch(harness, /rec-brand-mark::before|linear-gradient\(145deg,rgba\(205,80,108/);
    assert.doesNotMatch(harness, /Intent ·|Awaken ·|AHA ·/);
  }],
  ["subtitle deliverables", () => {
    for (const extension of ["captions.json", ".vtt", ".srt"]) assert.ok(harness.includes(extension), `harness: missing ${extension}`);
    assert.match(harness, /captionDuration\(text, holdMs\)/);
    assert.equal(CAPTION_MAX_CPS, 17);
    assert.equal(captionDuration("x".repeat(100), 3000), 5883);
  }],
  ["visible verification", () => {
    assert.match(harness, /Live verification/);
    assert.match(harness, /✓ Verified/);
    assert.match(harness, /rec-proof/);
  }],
  ["failure artifact", () => {
    assert.match(harness, /\.failed/);
    assert.match(readme, /failed assertion produces/);
    assert.match(harness, /\.mp4\.tmp\.mp4/);
    assert.match(harness, /Recording stopped/);
  }],
  ["recording composition", () => {
    assert.match(harness, /width: VIDEO_QUALITY_FLOOR\.width, height: VIDEO_QUALITY_FLOOR\.height/);
    assert.match(harness, /recordVideo: \{ dir: rawDir, size: SIZE \}/);
    assert.match(harness, /scale=\$\{OUTPUT_SIZE\.width\}:\$\{OUTPUT_SIZE\.height\}:flags=lanczos/);
    assert.match(harness, /videoStartedAt/);
    assert.match(harness, /classList\.toggle\("top", targetIsLow\)/);
    assert.match(harness, /AWAKEN_RECORD_KEEP_WEBM/);
    assert.match(harness, /recording requires one all-in-one origin/);
    assert.match(harness, /verifyFinalVideo\(temporaryMp4\)/);
    assert.match(harness, /product_revision: recordedProductRevision/);
    assert.match(harness, /recording requires a clean tracked source tree/);
    assert.match(harness, /fps=30/);
    assert.match(harness, /rec-brand/);
  }],
  ["no turn vocabulary", () => eachFlow((name, source) => {
    assert.doesNotMatch(source, /\bturns?\b/i, `${name}: use run/step/thread vocabulary`);
  })],
  ["real product surfaces", () => eachFlow((name, source) => {
    assert.match(source, /page\.|goto\(/, `${name}: no real product surface is driven`);
    assert.doesNotMatch(source, /mock|fake response/i, `${name}: scripted model result presented as real`);
  })],
  ["state runtime proof", () => {
    const source = requiredFlow("09-read-before-write.mjs");
    assert.match(source, /Start published test\|启动已发布版本测试/);
    assert.match(source, /State Machine blocks the unread write at runtime/);
    assert.match(source, /getByRole\("region", \{ name: \/Tool write\|工具 write\//);
    assert.doesNotMatch(source, /details\[data-tool="write"\]/);
  }],
  ["repeat-safe state", () => {
    const source = requiredFlow("09-read-before-write.mjs");
    assert.match(source, /from: \["read", "written"\]/);
    assert.match(source, /arrayContaining\(\["read", "written"\]\)/);
  }],
  ["runtime tool identity", () => {
    const source = requiredProof("03-tools-permissions.mjs");
    assert.match(source, /event\.type === "agent\.tool_use" && event\.name === "bash"/);
    assert.match(source, /evaluated_permission\)\.toBe\("ask"\)/);
    assert.match(source, /event\.type === "agent\.tool_result" && event\.tool_use_id === bashUseId/);
    assert.match(source, /deniedResult\?\.is_error\)\.toBe\(true\)/);
    assert.match(source, /latestIdle\?\.stop_reason\?\.type/);
    assert.match(source, /not\.toContain\("AWAKEN_APPROVAL_PROOF"\)/);
    assert.doesNotMatch(requiredFlow("09-read-before-write.mjs"), /\bRead\(|\bWrite\(/);
  }],
  ["credential safety", () => {
    const source = requiredProof("01-connect-model.mjs");
    assert.match(source, /oauth_helper: "gcloud"/);
    assert.match(source, /not\.toHaveProperty\("material_ref"\)/);
    assert.match(source, /not\.toHaveProperty\("oauth_command"\)/);
    assert.doesNotMatch(source, /console\.log\([^\n]*KEY/);
    assert.match(harness, /AWAKEN_RECORD_SETUP_TOKEN/);
    assert.match(harness, /\/v1\/auth\/local\/exchange/);
    assert.doesNotMatch(harness, /admin-token/);
  }],
  ["single model-connection workflow", () => {
    const source = requiredProof("01-connect-model.mjs");
    for (const claim of [
      "Add model access",
      "Configure model access",
      "Verify & import models",
      "connected model is immediately discoverable for Agent authoring",
      "/v1/config/provider-connections",
    ]) {
      assert.ok(source.includes(claim), `01-connect-model.mjs: missing ${claim}`);
    }
    for (const redundantPath of [
      "/v1/config/providers/",
      "/v1/config/endpoints/",
      "/v1/config/offerings",
    ]) {
      assert.ok(!source.includes(redundantPath), `01-connect-model.mjs: still uses ${redundantPath}`);
    }
  }],
  ["feature breadth", () => {
    const corpus = [...flows.values(), ...proofs.values()].join("\n");
    for (const claim of [
      "model", "agent", "permission", "memory", "State Machine", "trace",
      "Managed Agents", "ACP", "MCP", "sandbox", "Skill", "Deployment",
      "archive", "A2A", "access",
    ]) {
      assert.ok(corpus.toLowerCase().includes(claim.toLowerCase()), `series: missing ${claim}`);
    }
  }],
  ["interaction pacing", () => eachFlow((name, source) => {
    // A measured narration beat already owns reading/settling time. Requiring
    // an extra arbitrary sleep would duplicate that owner in tutorial flows.
    assert.match(source, /await (?:wait|beat)\(/, `${name}: allow the viewer to inspect an interaction`);
  })],
  ["caption-scene coupling", () => {
    const overview = requiredFlow("00-awaken-agents-overview.mjs");
    // The original reviewer owns this source gate. A short beat count did not
    // expose tasks completed before capture; visible submission must precede
    // waiting for the model. Frame/user review still owns comprehensibility.
    const preparation = overview.slice(overview.indexOf("export async function prepare"), overview.indexOf("async function waitForCustomerReply"));
    const visible = overview.slice(overview.indexOf("export async function run"));
    assert.doesNotMatch(preparation, /\/events|sendManagedEvents|waitForCustomerReply/,
      "overview: preparation must not complete the task before capture");
    // With two turns, the later send must not conceal a missing first send.
    // Bound the original submission check to the first result wait.
    const firstResult = visible.indexOf("await waitForCustomerReply(");
    assert.ok(firstResult >= 0, "overview: record the first model result checkpoint");
    assert.match(visible.slice(0, firstResult), /await type\(composer,[\s\S]*?await composer\.press\("Enter"\);/,
      "overview: record task submission before the model result");
    assert.match(harness, /\.rec-focus/);
  }],
  ["no static pauses", () => {
    // Reading dwell belongs to the measured caption, not an arbitrary cap;
    // only unexplained product waits are constrained here.
    assert.doesNotMatch(harness, /Math\.min\(5200,/);
    eachFlow((name, source) => {
      for (const match of source.matchAll(/await wait\(([0-9_]+)\)/g)) {
        const milliseconds = Number(match[1].replaceAll("_", ""));
        assert.ok(milliseconds <= 2500, `${name}: unexplained static wait is ${milliseconds}ms`);
      }
    });
  }],
  ["unsaved Agent preview", () => {
    const authoring = requiredFlow("02-build-agent.mjs");
    assert.match(authoring, /Start preview\|开始预览/);
    assert.match(authoring, /status\(\)\)\.toBe\(404\)/);
    assert.match(authoring, /publication\.source_revision/);
    assert.match(authoring, /Message to agent over AG-UI/);
    assert.match(authoring, /protocols(?:\(\?:\\\?\[\^#\]\*\)\?)?#protocol-ag-ui/);
    assert.match(authoring, /RUN_FINISHED/);
    assert.doesNotMatch(authoring, /Memory & resources|Memory 与资源/);
  }],
  ["MCP override proof", () => {
    const tools = requiredProof("20-tool-presentation.mjs");
    assert.match(tools, /mcp__issues__create_issue/);
    assert.match(tools, /config\.tools\)\.toEqual\(typedAgentTools\(\["read"\]\)\)/);
    assert.doesNotMatch(tools, /config\.tools\)\.toEqual\(\["read"\]\)/);
    assert.match(tools, /config\.mcp_servers/);
  }],
  ["Memory effect proof", () => {
    const memory = requiredFlow("08-durable-memory.mjs");
    assert.ok(matches(memory, /createManagedSession\(/g) >= 2, "memory: use two fresh sessions");
    assert.match(memory, /memory\.content/);
    assert.match(memory, /durablePolicy, hasWritingPreferenceFacts/);
    assert.match(memory, /customer-preferences\.txt/);
    assert.match(memory, /publication\.agent_inputs\.inputs/);
    assert.doesNotMatch(memory, /Save resources|保存资源/);
  }],
  ["recording test contract", () => {
    assert.match(readme, /intro\(intent, capability\)/);
    assert.match(readme, /checkpoint\(name, assertion\)/);
    assert.match(readme, /aha\(text\)/);
  }],
  ["series completeness", () => {
    assert.deepEqual(flowNames, MARKETING_STORIES.map((slug) => `${slug}.mjs`));
    assert.deepEqual([...proofs.keys()], PRODUCT_PROOFS.map((slug) => `${slug}.mjs`));
  }],
  ["customer relationship objective", () => eachFlow((name, source) => {
    for (const field of ["loyalty", "satisfaction", "advocacy"]) {
      assert.ok(storyLiteral(source, field), `${name}: explain how this story strengthens ${field}`);
    }
  })],
  ["complete close and bounded capture", () => {
    assert.match(harness, /MAX_FLOW_MS = 480_000/);
    assert.match(harness, /Runtime waits are editorially cut only after their real checkpoint succeeds/);
    assert.match(harness, /await showBrand\(activeStory\.aha, activeStory\.next_step\)/);
  }],
];

for (const [index, [name, check]] of checks.entries()) {
  try {
    check();
    console.log(`[review ${String(index + 1).padStart(3, "0")}/${checks.length}] PASS · ${name}`);
  } catch (error) {
    console.error(`[review ${String(index + 1).padStart(3, "0")}/${checks.length}] FIX · ${name} · ${error.message}`);
    process.exitCode = 1;
    break;
  }
}

if (!process.exitCode) console.log(`[review] ${checks.length}/${checks.length} static source checks passed; live recording and frame/user review remain required`);

function eachFlow(check) {
  for (const [name, source] of flows) check(name, source);
}

function requiredFlow(name) {
  const source = flows.get(name);
  assert.ok(source, `missing flow ${name}`);
  return source;
}

function requiredProof(name) {
  const source = proofs.get(name);
  assert.ok(source, `missing proof ${name}`);
  return source;
}

function storyLiteral(source, field) {
  const value = stories.get(source)?.[field];
  assert.ok(value, `missing story.${field}`);
  return value;
}

function matches(source, pattern) {
  return [...source.matchAll(pattern)].length;
}

function firstIndex(source, needles) {
  return Math.min(...needles.map((needle) => {
    const index = source.indexOf(needle);
    return index < 0 ? Number.POSITIVE_INFINITY : index;
  }));
}

function literalCallArgs(source, names) {
  const pattern = new RegExp(`await (?:${names.join("|")})\\(\\s*([\"'\\\`])([\\s\\S]*?)\\1`, "g");
  return [...source.matchAll(pattern)].map((match) => match[2]);
}
