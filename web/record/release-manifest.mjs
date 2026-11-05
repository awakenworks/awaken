import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { LIVE_PROVIDER_STORIES, MARKETING_STORIES, PRODUCT_PROOFS, PROOF_REENTRY_RULE, RECORDING_EDITION, recordingEvidence, publicationStories } from "./catalog.mjs";
import { VIDEO_QUALITY_FLOOR, inspectVideoProbe, videoProbeArgs } from "./support/video-quality.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "../..");
const outDir = resolve(here, "out");
const currentProductRevision = execFileSync("git", ["rev-parse", "HEAD"], {
  cwd: repo,
  encoding: "utf8",
}).trim();
const harnessSha256 = createHash("sha256").update(readFileSync(resolve(here, "harness.mjs"))).digest("hex");
const args = process.argv.slice(2);
if (args.length && (args.length !== 2 || args[0] !== "--collection")) throw new Error("usage: release-manifest.mjs [--collection <catalog collection>]");
const collection = args[1] ?? "all";
const slugs = publicationStories(collection);

const chapters = slugs.map((slug) => inspect(slug));
const productRevisions = [...new Set(chapters.flatMap((chapter) => chapter.product_revision ?? []))];
const manifest = {
  generated_at: new Date().toISOString(),
  collection,
  catalog_count: MARKETING_STORIES.length,
  quality_floor: VIDEO_QUALITY_FLOOR,
  passed: chapters.filter((chapter) => chapter.status === "passed").length,
  blocked: chapters.filter((chapter) => chapter.status !== "passed").length,
  all_publishable: chapters.every((chapter) => chapter.status === "passed")
    && productRevisions.length === 1
    && productRevisions[0] === currentProductRevision,
  current_product_revision: currentProductRevision,
  product_revisions: productRevisions,
  chapters,
  proof_only: {
    cases: PRODUCT_PROOFS,
    recorded: false,
    reentry_rule: PROOF_REENTRY_RULE,
  },
};
writeFileSync(resolve(outDir, "release-manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
console.log(`[manifest] ${manifest.passed}/${chapters.length} publishable; ${manifest.blocked} blocked`);
process.exit(manifest.all_publishable ? 0 : 1);

function inspect(slug) {
  const mp4 = resolve(outDir, `${slug}.mp4`);
  const storyPath = resolve(outDir, `${slug}.story.json`);
  if (!existsSync(mp4) || !existsSync(storyPath)) {
    return { slug, status: "blocked", reason: blockedReason(slug) };
  }
  const story = JSON.parse(readFileSync(storyPath, "utf8"));
  if (story.passed !== true) return { slug, status: "blocked", reason: story.failure ?? "story contract did not pass" };
  if (story.source_edition !== RECORDING_EDITION || story.evidence_kind !== recordingEvidence(slug).kind) {
    return { slug, status: "blocked", reason: "finished video lacks the current edition and evidence classification" };
  }
  if (!/^[0-9a-f]{40}$/.test(story.product_revision ?? "")) {
    return { slug, status: "blocked", reason: "finished video is not bound to an exact Awaken revision" };
  }
  if (story.product_revision !== currentProductRevision) {
    return {
      slug,
      status: "blocked",
      reason: `finished video targets ${story.product_revision}; current product revision is ${currentProductRevision}`,
    };
  }
  const flowSha256 = createHash("sha256").update(readFileSync(resolve(here, "flows", `${slug}.mjs`))).digest("hex");
  if (story.flow_source_sha256 !== flowSha256 || story.harness_sha256 !== harnessSha256) {
    return { slug, status: "blocked", reason: "finished video was recorded from an older story or harness" };
  }
  const captionsPath = resolve(outDir, `${slug}.captions.json`);
  if (!existsSync(captionsPath)) return { slug, status: "blocked", reason: "caption timeline is missing" };
  const probe = JSON.parse(execFileSync("ffprobe", videoProbeArgs(mp4), { encoding: "utf8", timeout: 15_000, killSignal: "SIGKILL" }));
  const { quality, defects } = inspectVideoProbe(probe, JSON.parse(readFileSync(captionsPath, "utf8")));
  if (defects.length) return { slug, status: "blocked", reason: `video quality gate failed: ${defects.join(", ")}`, quality };
  return {
    slug,
    status: "passed",
    promise: story.promise,
    effect: story.effect,
    product_revision: story.product_revision,
    source_edition: story.source_edition,
    evidence_kind: story.evidence_kind,
    recorded_at: story.recorded_at,
    quality,
    sha256: createHash("sha256").update(readFileSync(mp4)).digest("hex"),
  };
}

function blockedReason(slug) {
  if (LIVE_PROVIDER_STORIES.includes(slug)) return "external live-model traffic requires explicit operator authorization for an available Provider credential";
  return "recording has not completed its real all-in-one checkpoints";
}
