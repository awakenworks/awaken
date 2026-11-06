import { expect, it } from "vitest";
import { runtimeStatus } from "./readiness";

it("keeps installation, login and native runtime observations distinct", () => {
  // D1 native -> available to configure; D2 ACP not detected -> install;
  // D3 detected but login missing/required -> sign in; D4 available login ->
  // ready. These observations never attest a successful Agent execution.
  const runtime = { id: "acp:claude", label: "Claude", kind: "acp" as const, description: "" };
  expect(runtimeStatus({ ...runtime, kind: "native" })).toBe("ready");
  expect(runtimeStatus(runtime)).toBe("not_detected");
  for (const login_state of [undefined, "login_required"])
    expect(runtimeStatus({ ...runtime, local: { detected: true, login_state } })).toBe("login_required");
  expect(runtimeStatus({ ...runtime, local: { detected: true, login_state: "available" } })).toBe("ready");
});
