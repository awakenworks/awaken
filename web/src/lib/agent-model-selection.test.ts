import { describe, expect, it } from "vitest";
import {
  fallbackModelChoices,
  acpModelChoices,
  defaultSelectionForRuntime,
  executionRuntimeId,
  isAcpModelSelection,
  executableModelKey,
  executableModelSelection,
  modelMatchesExecutable,
  selectedModelId,
  modelSelectionLabel,
  modelSourceLabel,
  modelOptionLabel,
} from "./agent-model-selection";
import type { AgentConfig, ExecutableModelOption, RuntimeCap } from "./api/types";

const source = (patch: Partial<ExecutableModelOption> = {}): ExecutableModelOption => ({
  model_id: "same/model", provider_id: "provider", endpoint_id: "endpoint",
  backend_ref: "genai", dialect: "anthropic_messages", access_kind: "direct", readiness: "ready", ...patch,
});

describe("exact model access intent", () => {
  it.each<[AgentConfig["model"], string]>([
    ["literal-model", "literal-model"],
    [{ id: "legacy-model" }, "legacy-model"],
    [executableModelSelection(source()), "same/model"],
    [{ mode: "pinned", backend_ref: "genai", provider_identity_ref: "provider", model_ref: "pinned-model" }, "pinned-model"],
    [{ mode: "backend_exact", backend_ref: "acp:codex", model_ref: "gpt-a" }, "gpt-a"],
    [{ mode: "backend_default", backend_ref: "acp:codex" }, "acp:codex"],
    [{ mode: "profile", profile_id: "approved" }, "profile:approved"],
    [{ mode: "auto" }, "Automatic"],
  ])("labels a retained model selection without changing its intent: %j", (model, expected) => {
    // DT-MODEL-LABEL: literal/legacy/Target/pinned/exact -> actual model id;
    // backend default -> its reported executor; profile -> retained profile;
    // Auto alone -> Automatic. These cover every declared selection variant.
    // Display never drops a Target qualifier or consults mutable availability.
    const before = structuredClone(model);
    expect(modelSelectionLabel(model)).toBe(expected);
    expect(model).toEqual(before);
  });
  it("distinguishes BYOK and Cloud without exposing Cloud endpoint coordinates", () => {
    // DT-PICKER: same-name/same-provider BYOK+Cloud -> readable owner labels;
    // two direct routes -> exact endpoint disambiguation; Cloud -> no local
    // endpoint disclosure even beside direct routes or another Cloud option.
    const direct = source(), cloud = source({ access_kind: "brokered", endpoint_id: "internal-cloud-route" });
    const peers = [direct, cloud];
    expect(modelOptionLabel(direct, peers)).toContain("Your provider connection (BYOK)");
    expect(modelOptionLabel(cloud, peers)).toBe("same/model · provider · Awaken Cloud");
    expect(modelOptionLabel(cloud, [...peers, source({ access_kind: "brokered", endpoint_id: "other-cloud" })])).not.toContain("internal-cloud-route");
    expect(modelOptionLabel(direct, [...peers, source({ endpoint_id: "another-direct-route" })])).toContain("anthropic_messages · endpoint");
  });
  it("uses the same source description regardless of availability", () => {
    // DT-LABEL: L1 direct -> Workspace BYOK; L2 brokered -> Cloud; L3
    // readiness loss changes neither source nor credential owner. Catalog
    // display names are optional presentation data, never a routing fallback.
    expect(modelSourceLabel(source())).toBe("provider · Your provider connection (BYOK)");
    expect(modelSourceLabel(source({ access_kind: "brokered" }))).toBe("provider · Awaken Cloud");
    for (const readiness of ["ready", "credential_unavailable", "runtime_unavailable", "dialect_unavailable", "offering_unavailable"] as const)
      expect(modelSourceLabel(source({ access_kind: "brokered", readiness }))).toBe("provider · Awaken Cloud");
  });
  // Causes: same model spelling; independent provider/endpoint/dialect/executor/
  // access-kind axes; retained exact/partial target or legacy id.
  // Effects: E1 distinct source identity; E2 complete secret-free Target;
  // E3 changed qualifier refuses a match; E4 readable model name is retained.
  // Decision rules: R1 exact source -> all qualifiers; R2 any changed identity
  // axis -> distinct key; R3 any changed target qualifier -> no match; R4
  // omitted qualifier -> candidate match only, never availability or permission.
  it("authors the complete route rather than collapsing same-name models", () => {
    const option = source();
    expect(executableModelSelection(option)).toEqual({
      mode: "target", backend_ref: "genai",
      target: { model_id: "same/model", provider_id: "provider", protocol_endpoint_id: "endpoint", api_dialect: "anthropic_messages" },
    });
    const patches: Partial<ExecutableModelOption>[] = [
      { provider_id: "other" }, { endpoint_id: "other" }, { dialect: "open_ai_responses" },
      { backend_ref: "acp:codex" }, { access_kind: "brokered" },
    ];
    expect(new Set([option, ...patches.map(source)].map(executableModelKey)).size).toBe(6);
    // Readiness changes revoke use, but do not rename the retained source.
    expect(executableModelKey(source({ readiness: "credential_unavailable" }))).toBe(executableModelKey(option));
  });
  it("retains every authored narrowing coordinate", () => {
    const selection = executableModelSelection(source());
    expect(selectedModelId(selection)).toBe("same/model");
    expect(modelMatchesExecutable(selection, source())).toBe(true);
    for (const patch of [{ provider_id: "other" }, { endpoint_id: "other" }, { dialect: "open_ai_responses" }, { backend_ref: "acp:codex" }])
      expect(modelMatchesExecutable(selection, source(patch))).toBe(false);
    expect(modelMatchesExecutable("same/model", source())).toBe(true);
    expect(modelMatchesExecutable("same/model", source({ backend_ref: "acp:codex" }))).toBe(false);
    expect(modelMatchesExecutable({ mode: "target", backend_ref: "genai", target: { model_id: "same/model" } }, source())).toBe(true);
  });
});

const runtime = (login_state: string, choices: string[]): RuntimeCap => ({
  id: "acp:codex",
  label: "Codex",
  kind: "acp",
  cli: "codex",
  description: "test",
  local: {
    detected: true,
    login_state,
    negotiated: {
      modes: [],
      config_options: [{
        native_id: "model",
        name: "Model",
        current_value: "default",
        choices: choices.map((native_value) => ({ native_value, name: native_value })),
      }],
    },
  },
});

describe("ACP model choices", () => {
  it("derives only executable default/exact selections from live capabilities", () => {
    // Cause/effect decision table:
    // U1 login available + model choices -> one default plus every exact choice.
    // U2 login unavailable             -> no selectable backend.
    // U3 available but no model option -> default only.
    expect(acpModelChoices([runtime("available", ["gpt-a", "gpt-b"])]).map((row) => row.selection))
      .toEqual([
        { mode: "backend_default", backend_ref: "acp:codex" },
        { mode: "backend_exact", backend_ref: "acp:codex", model_ref: "gpt-a" },
        { mode: "backend_exact", backend_ref: "acp:codex", model_ref: "gpt-b" },
      ]);
    expect(acpModelChoices([runtime("login_required", ["gpt-a"])]), "U2").toEqual([]);
    expect(acpModelChoices([runtime("available", [])]), "U3").toHaveLength(1);
  });

  it("derives one execution root and resets ACP-specific configuration on a runtime change", () => {
    const configured = {
      mode: "backend_exact" as const,
      backend_ref: "acp:codex",
      model_ref: "gpt-a",
      configuration: { mode: "plan", options: { reasoning_effort: "high" } },
    };
    expect(isAcpModelSelection(configured)).toBe(true);
    expect(executionRuntimeId(configured)).toBe("acp:codex");
    expect(executionRuntimeId({ mode: "auto" })).toBe("awaken");
    expect(defaultSelectionForRuntime(runtime("available", ["gpt-a"]))).toEqual({
      mode: "backend_default",
      backend_ref: "acp:codex",
    });
    expect(defaultSelectionForRuntime(runtime("login_required", ["gpt-a"]))).toBeNull();
  });
});

// R1 BackendOwned, R2 Provider target, R3 legacy pinned ACP must use the same
// capability gating; Native targets remain Native. Provisioning is not runtime.
it("routes provider ACP authoring through the reported adapter capabilities", () => {
  for (const model of [
    { mode: "target", backend_ref: "acp:claude", target: { model_id: "test" } },
    { mode: "pinned", backend_ref: "acp:claude", model_ref: "test", provider_identity_ref: "p" },
  ] as const) {
    expect(isAcpModelSelection(model)).toBe(true);
    expect(executionRuntimeId(model)).toBe("acp:claude");
  }
  expect(isAcpModelSelection({ mode: "target", backend_ref: "genai", target: { model_id: "test" } })).toBe(false);
});

// DT-FALLBACK: one ready exact route -> readable choice with the original three
// binding coordinates. Two endpoint/dialect/access routes sharing those binding
// coordinates -> no choice, including an unavailable peer; never widen an exact
// source into a provider default. Other provider/backend -> independent choice.
it("offers only fallbacks representable by the existing binding contract", () => {
  const one = source();
  expect(fallbackModelChoices([one])[0]?.candidate).toEqual({ provider_identity_ref: "provider", model_ref: "same/model", backend_ref: "genai" });
  for (const peer of [source({ endpoint_id: "two" }), source({ dialect: "open_ai_chat" }), source({ access_kind: "brokered" }), source({ endpoint_id: "two", readiness: "credential_unavailable" })])
    expect(fallbackModelChoices([one, peer])).toEqual([]);
  expect(fallbackModelChoices([source({ readiness: "credential_unavailable" })])).toEqual([]);
  expect(fallbackModelChoices([one, source({ provider_id: "other" })])).toHaveLength(2);
});
