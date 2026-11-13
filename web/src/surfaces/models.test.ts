import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { CredentialSource, ProviderDriverDescriptor } from "../lib/api/types";
import { CloudModelBadge, CloudModelNotice, cloudModelUiState, modelCatalogPresentation } from "./model-cloud-capability";
import { fmtTokens, modelTestAgentConfig, modelTestAgentId } from "./models";
import {
  providerConnectionBaseUrl,
  providerConfigurationDefaults,
  providerDraftDefaults,
  credentialReusableForProvider,
  providerModelCountLabel,
} from "./provider-connection-panel";
import { authoredAgents } from "../lib/visible-agents";

vi.mock("../lib/app-state", () => ({ useApp: () => ({ t: (en: string) => en }) }));

it("renders a notice action only when the product can start Cloud sign-in", () => {
  // N1 loading/local/managed/ready -> no permanent setup notice; model sources
  // already explain access. N2 sign-in-required + callback -> one action;
  // N3 pending -> disabled. Local OAuth/API-key access share the same directory,
  // so default local presentation must not claim that all accounts use keys.
  // Cross state x callback presence x pending: a false predicate must supply
  // null to the shared slot, rather than an empty fragment reserving layout.
  for (const state of ["loading", "local", "managed", "ready", "sign_in_required"] as const) {
    for (const available of [false, true]) for (const loginPending of [false, true]) {
      const html = renderToStaticMarkup(createElement(CloudModelNotice, {
        state, loginPending, onSignIn: available ? () => {} : undefined,
      }));
      const hasNotice = state === "sign_in_required";
      const hasAction = state === "sign_in_required" && available;
      expect(html.includes('data-tone="info"')).toBe(hasNotice);
      expect(html.includes("ui-inline-notice__actions")).toBe(hasAction);
      expect(html.includes('disabled=""')).toBe(hasAction && loginPending);
    }
  }
  expect(renderToStaticMarkup(createElement(CloudModelBadge, { state: "local" }))).toBe("");
});

// UI cause/effect rules kept beside the executable tests:
// T1: C1 descriptor has a preferred endpoint -> E1 form uses its protocol and URL;
// endpoint identity remains server-derived. T2: C2 descriptor has no fixed endpoint
// -> E2 the URL stays empty and the dialect remains selectable.
// Cloud capability decision table:
// T7 unknown capabilities -> E7 no cloud action while loading.
// T8 cloud models off (regardless of Cloud login) -> E8 local/BYOK-only UI.
// T9 cloud models on + unauthenticated/authenticated -> E9 sign-in-required/ready.
// T10 hosted managed supply -> E10 read-only managed UI; no refresh or BYOK form.
// Catalog disclosure/action decision table:
// T11 managed supply -> E11 hide Endpoint/dialect/source and session test because
// those are Cloud operations concerns. T12 every other supply mode -> E12 retain
// the local configuration detail and its real session round-trip test.

const openai: ProviderDriverDescriptor = {
  provider_kind: "openai",
  display_name: "OpenAI",
  supported_dialects: ["open_ai_responses", "open_ai_chat"],
  auth_methods: ["api_key"],
  configuration_fields: [],
  default_endpoints: [
    {
      dialect: "open_ai_responses",
      base_url: "https://api.openai.com/v1",
    },
  ],
  supports_model_discovery: true,
};

describe("providerDraftDefaults", () => {
  it("uses the backend descriptor's preferred protocol and endpoint", () => {
    expect(providerDraftDefaults(openai)).toEqual({
      provider: "openai",
      endpointName: "",
      baseUrl: "https://api.openai.com/v1",
      dialect: "open_ai_responses",
    });
  });

  it("keeps providers without a fixed endpoint configurable", () => {
    expect(
      providerDraftDefaults({
        ...openai,
        provider_kind: "vertex",
        supported_dialects: ["vertex_gemini"],
        default_endpoints: [],
      }),
    ).toMatchObject({
      endpointName: "",
      baseUrl: "",
      dialect: "vertex_gemini",
    });
  });

  it("derives provider fields without owning provider endpoint rules", () => {
    const vertex: ProviderDriverDescriptor = {
      ...openai,
      provider_kind: "vertex",
      auth_methods: ["oauth"],
      supported_dialects: ["vertex_gemini"],
      configuration_fields: [
        { key: "project_id", label: "Project", kind: "text", required: true, advanced: false },
        { key: "location", label: "Location", kind: "text", required: true, advanced: false, placeholder: "global" },
      ],
      default_endpoints: [],
    };
    expect(providerConfigurationDefaults(vertex)).toEqual({
      project_id: "",
      location: "global",
    });
  });
});

describe("provider connection URL submission", () => {
  // Causes: blank input B; matching provider P; dialect default D; equal URL U.
  // Effects: inherit descriptor I (null) or preserve explicit override O.
  // Decision table: B -> I; !B & P & D & U -> I; all other rows -> O.
  // Equality is trimmed but otherwise exact: never normalize paths or queries,
  // compare another dialect/provider, or copy a discovery URL into inference.
  const descriptor: ProviderDriverDescriptor = {
    ...openai,
    default_endpoints: [
      ...openai.default_endpoints,
      { dialect: "open_ai_chat", base_url: "https://example.test/chat" },
    ],
  };
  const draft = { ...providerDraftDefaults(descriptor) };
  const withoutDefaults: ProviderDriverDescriptor = { ...descriptor, default_endpoints: [] };
  it.each([
    ["blank", "", "open_ai_responses", "openai", descriptor, null],
    ["whitespace", "  ", "open_ai_responses", "openai", undefined, null],
    ["default", draft.baseUrl, draft.dialect, "openai", descriptor, null],
    ["trimmed default", ` ${draft.baseUrl} `, draft.dialect, "openai", descriptor, null],
    ["switched dialect", "https://example.test/chat", "open_ai_chat", "openai", descriptor, null],
    ["custom", " https://custom.test/path?tenant=1 ", draft.dialect, "openai", descriptor, "https://custom.test/path?tenant=1"],
    ["other dialect URL", draft.baseUrl, "open_ai_chat", "openai", descriptor, draft.baseUrl],
    ["missing descriptor", draft.baseUrl, draft.dialect, "openai", undefined, draft.baseUrl],
    ["wrong provider", draft.baseUrl, draft.dialect, "other", descriptor, draft.baseUrl],
    ["missing default", draft.baseUrl, "unknown", "openai", descriptor, draft.baseUrl],
    ["no defaults", draft.baseUrl, draft.dialect, "openai", withoutDefaults, draft.baseUrl],
    ["path differs", `${draft.baseUrl}/`, draft.dialect, "openai", descriptor, `${draft.baseUrl}/`],
  ] as const)("%s", (_name, baseUrl, dialect, provider, selected, expected) => {
    expect(providerConnectionBaseUrl({ ...draft, baseUrl, dialect, provider }, selected)).toBe(expected);
  });
});

describe("provider credential compatibility", () => {
  const credential = (kind: CredentialSource["kind"], provider_id: string | null = "openai") => ({
    id: "cred_1",
    workspace_id: "workspace",
    kind,
    provider_id,
    status: "active",
    version: 1,
  }) as CredentialSource;

  it("offers only materializable credentials supported by the selected provider", () => {
    expect(credentialReusableForProvider(credential("vault"), openai)).toBe(true);
    expect(credentialReusableForProvider(credential("worker_local"), openai)).toBe(false);
    expect(credentialReusableForProvider(credential("env"), openai)).toBe(false);
    expect(credentialReusableForProvider(credential("oauth"), openai)).toBe(false);
    expect(credentialReusableForProvider(credential("vault", "anthropic"), openai)).toBe(false);
    expect(credentialReusableForProvider(credential("vault", null), openai)).toBe(false);
  });
});

describe("provider model count copy", () => {
  it.each([
    ["ja", 0, "0 モデル"], ["ja", 1, "1 モデル"], ["ja", 3, "3 モデル"],
    ["ar", 0, "عدد النماذج: 0"], ["ar", 1, "1 نموذج"], ["ar", 2, "عدد النماذج: 2"],
    ["ar", 3, "عدد النماذج: 3"],
  ] as const)("%s count %s uses the canonical catalog", (locale, count, label) => {
    // C1 explicit admitted locale + C2 singular/zero/plural count -> translated
    // count, exact number and no language-specific formatter owner. Cold calls
    // use the same bootstrap catalog as first paint, before async page loading.
    expect(providerModelCountLabel(count, locale)).toBe(label);
  });
  it("uses natural singular and plural labels", () => {
    expect(providerModelCountLabel(1, "en")).toBe("1 model");
    expect(providerModelCountLabel(3, "en")).toBe("3 models");
    expect(providerModelCountLabel(3, "zh")).toBe("3 个模型");
  });
});

describe("cloud model capability state", () => {
  const capabilities = (cloudModels: boolean, authenticated: boolean) => ({
    identity: {
      mode: "awaken-cloud" as const,
      cloud_login_enabled: true,
      authenticated,
    },
    models: {
      local_catalog_enabled: true,
      byok_enabled: true,
      cloud_models_enabled: cloudModels,
      profile_authoring_enabled: true,
    },
    surfaces: {
      managed_runtime: true,
      access_management: true,
    },
  });

  it("fails closed while capabilities are unknown or Cloud models are disabled", () => {
    expect(cloudModelUiState(undefined)).toBe("loading");
    expect(cloudModelUiState(capabilities(false, false))).toBe("local");
    expect(cloudModelUiState(capabilities(false, true))).toBe("local");
  });

  it("requires both the Cloud-model switch and an authenticated session", () => {
    expect(cloudModelUiState(capabilities(true, false))).toBe("sign_in_required");
    expect(cloudModelUiState(capabilities(true, true))).toBe("ready");
  });

  it("projects hosted supply independently from an interactive Cloud login", () => {
    const hosted = capabilities(true, false);
    hosted.models.local_catalog_enabled = false;
    hosted.models.byok_enabled = false;
    hosted.models.profile_authoring_enabled = false;
    expect(cloudModelUiState(hosted)).toBe("managed");
  });

  it("keeps hosted infrastructure and invalid session tests out of the user catalog", () => {
    expect(modelCatalogPresentation("managed")).toEqual({
      showSupplyInfrastructure: false,
      allowSessionTest: false,
    });
    for (const state of ["loading", "local", "sign_in_required", "ready"] as const) {
      expect(modelCatalogPresentation(state)).toEqual({
        showSupplyInfrastructure: true,
        allowSessionTest: true,
      });
    }
  });
});

describe("live model test publication", () => {
  it("pins the chosen source in the existing real test publication", () => {
    // C1 same model id + C2 different exact endpoint -> R1 separate test
    // publication identities and exact Target; testing cannot fall through to
    // another account/endpoint merely because its model spelling is equal.
    const first = { mode: "target" as const, backend_ref: "genai", target: { model_id: "m", provider_id: "p", protocol_endpoint_id: "one", api_dialect: "open_ai_chat" } };
    const second = { ...first, target: { ...first.target, protocol_endpoint_id: "two" } };
    expect(modelTestAgentConfig(first).model).toEqual(first);
    expect(modelTestAgentId(first)).not.toBe(modelTestAgentId(second));
  });
  it("creates a deterministic hidden Agent pinned to the selected model", () => {
    expect(modelTestAgentId("deepseek-e2e")).toBe(modelTestAgentId("deepseek-e2e"));
    expect(modelTestAgentId("deepseek-e2e")).not.toBe(modelTestAgentId("other"));
    expect(modelTestAgentConfig("deepseek-e2e")).toMatchObject({
      id: modelTestAgentId("deepseek-e2e"),
      model: { id: "deepseek-e2e" },
      // DT-TOOLS: an empty legacy tool list means deployment defaults, not
      // zero capability. A connection-only test explicitly disables the typed
      // toolset default, including tools discovered after this publication.
      tools: [{ type: "agent_toolset_20260401", default_config: { enabled: false, permission_policy: { type: "always_ask" } }, configs: [] }],
      metadata: { "awaken.internal": "model-test" },
    });
  });

  it("does not expose internal model-test publications in Agent choices", () => {
    expect(authoredAgents([
      modelTestAgentConfig("deepseek-e2e"),
      { ...modelTestAgentConfig("other"), id: "human-agent", metadata: {} },
    ])).toHaveLength(1);
  });
});

describe("model limit disclosure", () => {
  // T1 absent/null metadata -> explicit localized unknown; T2 zero -> 0,
  // never unknown/unlimited; T3 positive counts -> existing compact format.
  it.each([[undefined, "未提供"], [null, "未提供"], [0, "0"], [200_000, "200k"], [1_000_000, "1M"]])("formats %s", (value, expected) => {
    expect(fmtTokens(value as number | null | undefined, "未提供")).toBe(expected);
  });
});
