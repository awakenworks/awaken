// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Read-only progressive glossary trigger backed by @awaken/ui/glassbox TermHelp.
import { TermHelp } from "@awaken/ui/glassbox";
import { text as uiText, useTranslationUpdates } from "../../i18n";

export type AgentGlossaryTerm =
  | "durable_session"
  | "state_machine"
  | "client_sessions"
  | "llm_gateway"
  | "rust_embedded"
  | "sandbox_tier";

interface GlossaryEntry {
  readonly purpose: string;
  readonly benefit: string;
  readonly term: string;
}

export const AGENT_GLOSSARY_KEYS: readonly AgentGlossaryTerm[] = [
  "durable_session",
  "state_machine",
  "client_sessions",
  "llm_gateway",
  "rust_embedded",
  "sandbox_tier",
] as const;

export function agentGlossaryEntry(termKey: AgentGlossaryTerm): GlossaryEntry {
  switch (termKey) {
    case "durable_session":
      return {
        purpose: uiText("Persists every message, tool approval, and artifact into an atomic commit ledger."),
        benefit: uiText("Long-running work and pending approvals survive process crashes, OOM kills, and rolling upgrades with zero data loss."),
        term: uiText("Durable Execution Session"),
      };
    case "state_machine":
      return {
        purpose: uiText("Enforces declarative tool-order rules outside the sandbox before any mutating tool runs."),
        benefit: uiText("Blocks unauthorized writes or skipped verification steps deterministically instead of relying on prompt wording."),
        term: uiText("Behavioral State Machine"),
      };
    case "client_sessions":
      return {
        purpose: uiText("Creates a durable Session on your trusted backend and mints a short-lived browser access token."),
        benefit: uiText("Streams responses straight to web and mobile clients without ever exposing workspace service API keys."),
        term: uiText("POST /v1/awaken/client-sessions"),
      };
    case "llm_gateway":
      return {
        purpose: uiText("Routes stateless Claude Platform (/v1/messages) and OpenAI-compatible requests through connected BYOK or local ACP models."),
        benefit: uiText("Existing applications switch baseURL only, gaining unified key governance, model hot-swapping, and auditing."),
        term: uiText("Stateless LLM Gateway"),
      };
    case "rust_embedded":
      return {
        purpose: uiText("Embeds Awaken's durable agent runtime directly inside a single Rust binary without starting Awaken Server."),
        benefit: uiText("Runs with minimal memory and millisecond cold starts in CLIs, desktop apps, and edge microservices."),
        term: uiText("Track B · awaken-runtime"),
      };
    case "sandbox_tier":
      return {
        purpose: uiText("Isolates tool execution inside OS namespaces, Docker containers, or Kubernetes Pods with idle reclamation."),
        benefit: uiText("Contains untrusted commands and files while avoiding container cold starts and orphan resource leaks."),
        term: uiText("Five-Tier Execution Sandbox"),
      };
  }
}

export function AgentTermHelp({ termKey }: { readonly termKey: AgentGlossaryTerm }) {
  useTranslationUpdates();
  const entry = agentGlossaryEntry(termKey);
  return (
    <TermHelp
      purpose={entry.purpose}
      benefit={entry.benefit}
      term={entry.term}
      labels={{
        purpose: uiText("Purpose"),
        benefit: uiText("Benefit"),
        term: uiText("Term"),
        triggerAriaPrefix: uiText("Glossary help"),
        formatTriggerAriaLabel: (term) =>
          uiText("Glossary help: {value0}", { values: { value0: term } }),
      }}
    />
  );
}
