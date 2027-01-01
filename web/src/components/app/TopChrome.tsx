// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Top chrome displays Workspace context but is not an authority source.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ChevronDown, Search } from "@awaken/ui/icons";
import { AppearanceSelect, BrandMark } from "@awaken/ui/brand/react";
import { Button as SharedButton, Popover } from "@awaken/ui/core";
import { SuiteSwitcher } from "@awaken/ui/suite";

import { useApp } from "../../lib/app-state";
import { hostedSessionEntry, suiteCloudUrl, suiteHubUrl, suiteObjectsWorkspaceChoiceUrl, suiteProductEntryUrl, useSuiteNavigation } from "../../lib/suite-navigation";
import { LanguageSelect } from "../../i18n";
import { type ReactNode, useRef, useState } from "react";
import { api, AUTHENTICATION_REQUIRED_EVENT } from "../../lib/api/client";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import LocalBrowserHandoff from "./LocalBrowserHandoff";

export function openPalette() {
  window.dispatchEvent(new CustomEvent("awaken:open-palette"));
}

export default function TopChrome({ assistant }: { assistant?: ReactNode } = {}) {
  useTranslationUpdates();
  const app = useApp();
  const suiteNavigation = useSuiteNavigation();
  const capabilities = useConfigCapabilities();
  const signOutPending = useRef(false);
  const [signingOut, setSigningOut] = useState(false);
  const [signOutFailed, setSignOutFailed] = useState(false);
  const [identityEpoch, setIdentityEpoch] = useState(0);
  const hubUrl = suiteHubUrl(suiteNavigation.data, suiteNavigation.isError);
  // Reuse the existing untrusted-continuation encoder. Cloud must reauthorize
  // this page on return; no product token or launch target is transported.
  const currentPage = globalThis.location?.href;
  const workContext = hostedSessionEntry({ hub_url: hubUrl && currentPage ? suiteCloudUrl(hubUrl, "/home") : null }, "", currentPage ?? "");
  const cloudContext = workContext.kind === "redirect" ? new URL(workContext.url).search : "";
  async function signOut() {
    if (signOutPending.current) return;
    signOutPending.current = true;
    setSigningOut(true);
    setSignOutFailed(false);
    try {
      await api.del("/v1/session", AbortSignal.timeout(15_000));
      // The existing gate clears all scoped queries and re-observes IAM. The
      // menu never owns a second authenticated-state flag or credential store.
      window.dispatchEvent(new Event(AUTHENTICATION_REQUIRED_EVENT));
    } catch {
      setSignOutFailed(true);
    } finally {
      signOutPending.current = false;
      setSigningOut(false);
    }
  }
  return (
    <header className="topbar">
      {(hubUrl ? (
        <SuiteSwitcher
          aria-label={uiText("Awaken products")}
          currentLabel={uiText("Current product and Workspace")}
          destinations={[
            { id: "home", label: uiText("Cloud home"), href: suiteCloudUrl(hubUrl, "/home") + cloudContext },
            { id: "products", label: uiText("All products and Workspaces"), href: suiteCloudUrl(hubUrl, "/products") },
            { id: "billing", label: uiText("Usage & Billing"), href: suiteCloudUrl(hubUrl, "/usage-billing") + cloudContext },
            { id: "settings", label: uiText("Cloud settings"), href: suiteCloudUrl(hubUrl, "/settings") + cloudContext },
          ]}
          placement="bottom-start"
          products={[
            { id: "awaken", label: "Awaken Agents", description: app.workspaceName, icon: <BrandMark mark="agents" />, isCurrent: true },
            {
              id: "flow", label: "Awaken Workforce",
              description: uiText("Plan work and coordinate outcomes"),
              href: suiteProductEntryUrl(hubUrl, "flow"),
              icon: <BrandMark mark="workforce" />,
              subItems: [
                { id: "business-data", label: uiText("Business Data & Actions"), description: uiText("Workforce module"), href: suiteObjectsWorkspaceChoiceUrl(hubUrl), icon: <BrandMark mark="objects" /> },
              ],
            },
          ]}
          trigger={<button className="brand-anchor brand-anchor--switcher" type="button">
            <BrandMark mark="agents" />
            <span className="brand-copy">
              <strong>Awaken</strong>
              <small>Agents</small>
            </span>
            <ChevronDown className="brand-chevron" />
          </button>}
        />
      ) : (
        <div className="brand-anchor" aria-label="Awaken Agents">
          <BrandMark mark="agents" />
          <span className="brand-copy">
            <strong>Awaken</strong>
            <small>Agents</small>
          </span>
        </div>
      ))}
      <span className="crumb-sep" />
      <div className="workspace-context" title={app.workspaceId}>
        <span className="mut">{uiText("Workspace")}</span>
        <strong>{app.workspaceName}</strong>
      </div>

      <span style={{ flex: 1 }} />
      <div className="topbar-actions">
        <button
          type="button"
          className="search-box"
          onClick={(event) => {
            event.currentTarget.focus();
            openPalette();
          }}
          aria-label={uiText("Search…")}
        >
          <Search />
          <span>{uiText("Search…")}</span>
          <kbd>⌘K</kbd>
        </button>
        {assistant}
        <Popover
          onOpenChange={() => setIdentityEpoch(epoch => epoch + 1)}
          aria-label={uiText("Account and organization")}
          content={<div className="identity-menu">
            <small>{uiText("Signed in as")}</small>
            <strong>{app.userName}</strong>
            <span>{app.organizationName}</span>
            <span className="mono mut" title={app.workspaceId}>{app.workspaceName}</span>
            <small>{uiText("Preferences")}</small>
            <LanguageSelect />
            <AppearanceSelect labels={{
              label: uiText("Appearance"),
              system: uiText("System"),
              light: uiText("Light"),
              dark: uiText("Dark"),
            }} />
            {(hubUrl ? <a href={suiteCloudUrl(hubUrl, "/logout")}>{uiText("Sign out of Awaken Cloud")}</a> : null)}
            {capabilities.data?.identity.mode === "self-managed" && <>
              <LocalBrowserHandoff key={identityEpoch} />
              <SharedButton disabled={signingOut} onClick={() => void signOut()}>{uiText("Sign out of this browser")}</SharedButton>
              {signOutFailed && <p role="alert">{uiText("Sign-out was not confirmed. Try again.")}</p>}
            </>}
          </div>}
          placement="bottom-end"
        >
          <SharedButton className="chrome-btn identity-trigger" type="button" title={app.userName} aria-label={uiText("Account: {value0}", { values: { value0: app.userName } })}>
            {app.userName.trim().charAt(0).toUpperCase() || "U"}
          </SharedButton>
        </Popover>
      </div>
    </header>
  );
}
