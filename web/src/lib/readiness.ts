// @formal surface requirement=runtime.capabilities.capability_floor
// @formal reason: Runtime status projects advertised installation/login facts without attesting execution.
import type { RuntimeCap } from "./api/types";

export function runtimeStatus(runtime: RuntimeCap): "ready" | "login_required" | "not_detected" {
  if (runtime.kind === "native") return "ready";
  if (!runtime.local?.detected) return "not_detected";
  return runtime.local.login_state === "available" ? "ready" : "login_required";
}
