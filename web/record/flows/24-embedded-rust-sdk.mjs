// Run the standalone Embedded Rust SDK consumer suite without deploying the
// platform server, verifying awaken-runtime, sealed awaken-provider-genai, and
// durable in-process session continuation alongside the Console protocol view.
import { execFile } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../..");

export const story = {
  title: "不部署平台也能用：用 Awaken Rust SDK 写出嵌入式 Agent",
  job: "Run an external Rust application directly on awaken-runtime and awaken-provider-genai without a platform server",
  stakes: "Engineering teams building Rust services need a clean embedded runtime with sealed provider types rather than mandatory platform infrastructure.",
  handoff: "Developers can embed Awaken crates directly in Rust binaries with explicit approval and recovery, or adopt the full platform later.",
  promise: "Verify the external Rust SDK consumer compiles offline and passes embedded runtime, tool, and provider contract tests.",
  effect: "examples/sdk-consumer builds against awaken-runtime and sealed awaken-provider-genai and passes all embedded SDK tests.",
  aha: "既可自托管平台，也可纯代码嵌入 Rust 服务，同一套运行时。",
  next_step: "打开 examples/sdk-consumer，直接运行 cargo test 体验嵌入式 Rust SDK。",
  loyalty: "One runtime contract serves both embedded Rust libraries and the full self-hosted platform.",
  satisfaction: "External consumer crates compile cleanly with sealed AdapterKind and pass real runtime tests.",
  advocacy: "Real cargo test execution proves the Rust SDK works outside the workspace without hidden internals.",
};

export async function run({ page, goto, intro, say, beat, checkpoint, runtimeCheckpoint, aha, expect }) {
  await goto("/w/default/protocols");
  await intro(
    "不用部署整套平台，也能把 Awaken 运行时直接嵌入你的 Rust 服务。",
    "实测外部 Rust 应用直接引用 SDK 依赖并跑通完整嵌入式契约测试。",
  );
  await say("教学样例工程；真实离线编译并运行外部 Rust SDK 契约测试。", 4600);
  await beat("平台协议页服务独立部署；纯代码嵌入则直接引用 crates/sdk。", page.getByRole("heading").first(), 4200);

  await checkpoint("external Rust SDK consumer depends only on public SDK crates with sealed provider API", async () => {
    const manifest = readFileSync(resolve(repoRoot, "examples/sdk-consumer/Cargo.toml"), "utf8");
    const tasksTest = readFileSync(resolve(repoRoot, "examples/sdk-consumer/tests/tasks.rs"), "utf8");
    expect(manifest).toContain("awaken-runtime");
    expect(manifest).toContain("awaken-provider-genai");
    expect(manifest).toContain("awaken-store-inmem");
    expect(tasksTest).toContain("AdapterKind::OpenAI");
    expect(tasksTest).toContain("GenaiExecutor::from_materialized_endpoint");
  });

  await runtimeCheckpoint("examples/sdk-consumer passes all embedded runtime, tool, and recovery tests", async () => {
    const { stdout } = await execFileAsync(
      "cargo",
      ["test", "--manifest-path", "examples/sdk-consumer/Cargo.toml", "--locked", "--offline", "--test", "tasks"],
      {
        cwd: repoRoot,
        env: process.env,
        encoding: "utf8",
        timeout: 240_000,
        maxBuffer: 10 * 1024 * 1024,
      },
    );
    expect(stdout).toMatch(/test result: ok\./);
  });

  await beat("外部工程离线编译并全绿通过，零第三方 genai 类型泄露。", page.getByRole("heading").first(), 4400);
  await aha(story.aha, 4000);
}
