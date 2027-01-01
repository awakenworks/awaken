// @formal surface requirement=model.routing.exact_binding
// @formal reason: Cloud model capability display is perception of provider facts, not execution binding
// @formal reason: proof.
import { text as uiText, useTranslationUpdates } from "../i18n";
import { Info } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
import { Pill } from "../components/ui";
import type { ConfigCapabilitiesView } from "../lib/api/types";

export type CloudModelUiState = "loading" | "local" | "sign_in_required" | "ready" | "managed";

export interface ModelCatalogPresentation {
  showSupplyInfrastructure: boolean;
  allowSessionTest: boolean;
}

/** Hosted supply is a product catalog, not a provider-configuration surface.
 * The same capability projection controls both disclosure and actions. */
export function modelCatalogPresentation(state: CloudModelUiState): ModelCatalogPresentation {
  const managed = state === "managed";
  return {
    showSupplyInfrastructure: !managed,
    allowSessionTest: !managed,
  };
}

export function cloudModelUiState(
  capabilities: ConfigCapabilitiesView | undefined,
): CloudModelUiState {
  if (!capabilities) return "loading";
  if (!capabilities.models.cloud_models_enabled) return "local";
  if (!capabilities.models.local_catalog_enabled) return "managed";
  return capabilities.identity.authenticated ? "ready" : "sign_in_required";
}

export function CloudModelBadge({ state }: { state: CloudModelUiState }) {
  useTranslationUpdates();
  if (state === "managed") return <Pill tone="agent">{uiText("Awaken Cloud · Managed")}</Pill>;
  if (state === "ready") return <Pill tone="agent">Awaken Cloud</Pill>;
  if (state === "sign_in_required") {
    return <Pill tone="neutral">{uiText("Cloud · sign in required")}</Pill>;
  }
  return null;
}

export function CloudModelRefresh({
  state,
  pending,
  onRefresh,
}: {
  state: CloudModelUiState;
  pending: boolean;
  onRefresh: () => void;
}) {
  useTranslationUpdates();
  if (state !== "ready") return null;
  return (
    <Button disabled={pending} onClick={onRefresh}>
      {(pending ? uiText("Refreshing Cloud…") : uiText("Refresh Cloud models"))}
    </Button>
  );
}

export function CloudModelNotice({
  state,
  loginPending = false,
  onSignIn,
}: {
  state: CloudModelUiState;
  loginPending?: boolean;
  onSignIn?: () => void;
}) {
  useTranslationUpdates();
  const message = state === "sign_in_required"
    ? uiText("Cloud models are enabled, but this deployment has no authenticated Awaken Cloud session.")
    : null;
  if (!message) return null;
  return (
    <InlineNotice
      tone="info"
      icon={<Info />}
      actions={state === "sign_in_required" && onSignIn ? (
        <Button disabled={loginPending} onClick={onSignIn}>
          {(loginPending ? uiText("Waiting for sign-in…") : uiText("Sign in to Awaken Cloud"))}
        </Button>
      ) : null}
      style={{ margin: "0 16px 12px" }}
    >
      <span>{message}</span>
    </InlineNotice>
  );
}
