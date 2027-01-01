// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Local setup coordinates authentication requests, route state, and mutations at the
// @formal reason: browser boundary.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Button, Card, CopyButton } from "@awaken/ui/core";
import { useQueryClient } from "@tanstack/react-query";
import { FormEvent, ReactNode, useEffect, useRef, useState } from "react";
import {
  ApiClientError,
  AUTHENTICATION_REQUIRED_EVENT,
  api,
  clearProductSessionBearer,
  getToken,
  resolveWorkspaceContext,
} from "../../lib/api/client";
import {
  hostedAccessFailure,
  hostedBootstrapDecision,
  hostedSessionEntry,
  suiteNavigationQuery,
} from "../../lib/suite-navigation";

import { useApp } from "../../lib/app-state";
import { LanguageSelect } from "../../i18n";
import { SecretField } from "../ui/SecretField";

type State = "checking" | "ready" | "setup" | "denied" | "unavailable";

export default function LocalSetupGate({ children }: { children: ReactNode }) {
  useTranslationUpdates();
  const app = useApp();
  const queryClient = useQueryClient();
  const [state, setState] = useState<State>("checking");
  const [token, setToken] = useState("");
  const [secretRevision, setSecretRevision] = useState(0);
  const [error, setError] = useState("");
  const [requestId, setRequestId] = useState("");
  const [cloudEntryUrl, setCloudEntryUrl] = useState("");
  const [attempt, setAttempt] = useState(0);
  const [submitting, setSubmitting] = useState(false);
  const [checkRequired, setCheckRequired] = useState(false);
  const exchangePending = useRef(false);
  // Parsing is pure during StrictMode's repeated render. The committed effect
  // removes the dedicated fragment before any asynchronous discovery or read.
  const handoff = useRef((() => {
    const values = new URLSearchParams(window.location.hash.slice(1));
    const tokens = values.getAll("local-setup");
    return {
      present: values.has("local-setup"),
      token: values.size === 1 && tokens.length === 1 && tokens[0].trim()
        ? tokens[0].trim() : undefined,
    };
  })());

  useEffect(() => {
    // Initialization owns its own 401 -> setup transition. Listening while the
    // gate is already checking would turn that expected 401 into a restart
    // loop: /v1/session -> auth event -> initialize -> /v1/session. The global
    // event is only needed after authenticated product screens are mounted.
    if (state !== "ready") return;
    const requireAuthentication = () => {
      queryClient.clear();
      setError("");
      setToken("");
      setState("checking");
      setAttempt((current) => current + 1);
    };
    window.addEventListener(AUTHENTICATION_REQUIRED_EVENT, requireAuthentication);
    return () => window.removeEventListener(AUTHENTICATION_REQUIRED_EVENT, requireAuthentication);
  }, [queryClient, state]);

  useEffect(() => {
    let active = true;
    if (handoff.current.present) {
      window.history.replaceState(window.history.state, "", window.location.pathname + window.location.search);
      handoff.current.present = false;
    }
    async function initialize() {
      let navigation;
      try {
        navigation = await queryClient.fetchQuery(suiteNavigationQuery);
      } catch (cause) {
        if (!active) return;
        if (cause instanceof ApiClientError && cause.status === 401) {
          setState("setup");
        } else {
          setState("unavailable");
        }
        return;
      }
      if (!active) return;
      const bootstrap = hostedBootstrapDecision(
        navigation,
        getToken(),
        window.location.href,
        window.location.pathname,
      );
      if (bootstrap.kind === "redirect") {
        window.location.replace(bootstrap.url);
        return;
      }
      if (bootstrap.kind === "verify") {
        handoff.current.token = undefined;
        try {
          const context = await resolveWorkspaceContext();
          app.setIdentityPresentation({
            workspaceName: context.workspace_display_name,
            organizationName: context.organization_display_name,
            userName: context.user_display_name,
            principalScopeKey: context.principal_scope_key,
          });
          if (active) setState("ready");
        } catch (cause: unknown) {
          if (!active) return;
          const failure = cause instanceof ApiClientError
            ? hostedAccessFailure(cause.status)
            : "unavailable";
          if (failure === "restart") {
            clearProductSessionBearer();
            const restart = hostedSessionEntry(navigation, "", window.location.href);
            if (restart.kind === "redirect") window.location.replace(restart.url);
            return;
          }
          if (failure === "denied" && cause instanceof ApiClientError) {
            const restart = hostedSessionEntry(navigation, "", window.location.href);
            setCloudEntryUrl(restart.kind === "redirect" ? restart.url : navigation.hub_url ?? "");
            setRequestId(cause.requestId ?? "");
            setState("denied");
            return;
          }
          setState("unavailable");
        }
        return;
      }
      try {
        await api.get("/v1/session");
      } catch (cause: unknown) {
        if (!active) return;
        if (cause instanceof ApiClientError && cause.status === 401) {
          const automatic = handoff.current.token;
          handoff.current.token = undefined;
          if (automatic) {
            await authorize(automatic, () => active);
            return;
          }
          setCheckRequired(false);
          setState("setup");
          return;
        }
        if (!(cause instanceof ApiClientError && cause.status === 404)) {
          setState("unavailable");
          return;
        }
      }
      handoff.current.token = undefined;
      if (!active) return;
      try {
        const context = await resolveWorkspaceContext();
        app.setIdentityPresentation({
          workspaceName: context.workspace_display_name,
          organizationName: context.organization_display_name,
          userName: context.user_display_name,
          principalScopeKey: context.principal_scope_key,
        });
        if (active) setState("ready");
      } catch (cause) {
        if (!active) return;
        setState(cause instanceof ApiClientError && cause.status === 401 ? "setup" : "unavailable");
      }
    }
    void initialize();
    return () => { active = false; };
  }, [attempt, queryClient]);

  async function authorize(value: string, active: () => boolean = () => true) {
    if (!value || exchangePending.current || checkRequired) return;
    exchangePending.current = true;
    setSubmitting(true);
    setToken("");
    setSecretRevision(current => current + 1);
    setError("");
    try {
      await api.post("/v1/auth/local/exchange", { setup_token: value });
      if (!active()) return;
      // Acknowledged authentication is not replayed if a later Workspace read
      // fails. Initialization observes the original HttpOnly session instead.
      setState("checking");
      setAttempt((current) => current + 1);
    } catch (cause) {
      if (!active()) return;
      const refused = cause instanceof ApiClientError && [400, 401, 403].includes(cause.status);
      setCheckRequired(!refused);
      setState("setup");
      setError(refused
        ? "This setup token is invalid, expired, or already used. Run the command below for a new one; Awaken can keep running."
        : "Browser authorization was not confirmed. Check this browser before entering another setup token.");
    } finally {
      exchangePending.current = false;
      if (active()) setSubmitting(false);
    }
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    await authorize(token.trim());
  }

  if (state === "ready") return children;
  if (state === "checking") return <div className="local-setup-loading" role="status">{uiText("Checking access to Awaken…")}</div>;
  if (state === "unavailable") return (
    <main className="local-setup-page">
      <Card>
        <p className="eyebrow">{uiText("CONNECTION FAILED")}</p>
        <h1>{uiText("Awaken is not reachable")}</h1>
        <p className="hint">{uiText("Check that the Awaken service is running and that this address is correct, then try again.")}</p>
        <Button variant="primary" onClick={() => {
          setState("checking");
          setAttempt((current) => current + 1);
        }}>{uiText("Try again")}</Button>
      </Card>
    </main>
  );
  if (state === "denied") return (
    <main className="local-setup-page">
      <Card>
        <p className="eyebrow">{uiText("ACCESS DENIED")}</p>
        <h1>{uiText("This Workspace is not available to your account")}</h1>
        <p className="hint">{uiText("Choose another organization or ask an administrator to assign this Awaken Workspace role.")}</p>
        {requestId && <p className="hint">{uiText("Request ID")}: <code>{requestId}</code></p>}
        <Button variant="primary" onClick={() => window.location.replace(cloudEntryUrl)}>
          {uiText("Choose organization")}
        </Button>
      </Card>
    </main>
  );
  return (
    <main className="local-setup-page">
      <Card>
        <div className="row" style={{ justifyContent: "space-between" }}>
          <p className="eyebrow">{uiText("LOCAL SIGN-IN")}</p>
          <LanguageSelect />
        </div>
        <h1>{uiText("Authorize this browser")}</h1>
        <p className="hint">{uiText("Your browser normally signs in when Awaken opens. To authorize it again, run this command on the computer running Awaken. Your work stays in place.")}</p>
        <div className="row" style={{ flexWrap: "wrap" }}>
          <code dir="ltr" style={{ minWidth: 0, overflowWrap: "anywhere" }}>awaken console{window.location.port ? ` --port ${window.location.port}` : ""} --no-browser</code>
          <CopyButton value={`awaken console${window.location.port ? ` --port ${window.location.port}` : ""} --no-browser`}
            label={uiText("Copy command")} copiedLabel={uiText("Copied")} />
        </div>
        <p className="hint">{uiText("Use the same --config or --data-dir as the running service if you changed the defaults. Paste the new setup token below to continue on this page. No restart is needed.")}</p>
        <p className="hint">{uiText("The token works once within five minutes. After authorization, this browser stays signed in for up to 30 days unless you sign out.")}</p>
        <form onSubmit={submit}>
          <fieldset disabled={submitting || checkRequired} style={{ border: 0, padding: 0, margin: 0 }}>
            <SecretField key={secretRevision} label={uiText("Setup token")} hasStored={false}
              onChange={intent => setToken(intent.mode === "replace" ? intent.value ?? "" : "")} />
          </fieldset>
          {error && <p className="error" role="alert">{uiText(error)}</p>}
          <Button variant="primary" type="submit" disabled={!token.trim() || checkRequired} loading={submitting}>{uiText("Continue to Awaken")}</Button>
        </form>
        {checkRequired ? <Button onClick={() => { setState("checking"); setAttempt((current) => current + 1); }}>
          {uiText("Check browser authorization")}
        </Button> : null}
      </Card>
    </main>
  );
}
