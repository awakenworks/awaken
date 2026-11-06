// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Shared status, identifier, title, and time labels centralize human-facing projection
// @formal reason: without selecting durable state or authority.
import { textForLocale } from "../i18n";
import type { Locale } from "./app-state";
import { localeTag } from "./format";

const STATUS_LABELS: Record<string, string> = {
  pending: "Pending",
  running: "Running",
  completed: "Completed",
  failed: "Failed",
  canceled: "Canceled",
  idle: "Idle",
  rescheduling: "Rescheduling",
  terminated: "Stopped",
  active: "Active",
  archived: "Archived",
  valid: "Valid",
  invalid: "Invalid",
  unknown: "Not verified",
};

const CREDENTIAL_KIND_LABELS: Record<string, string> = {
  vault: "Stored secret",
  worker_local: "Worker-provided",
  environment: "Environment variable",
};

function label(table: Record<string, string>, value: string, locale: Locale): string {
  return table[value] ? textForLocale(locale, table[value]) : value.replaceAll("_", " ").replace(/^./, (first) => first.toUpperCase());
}

export function statusLabel(value: string, locale: Locale): string {
  return label(STATUS_LABELS, value, locale);
}

export function credentialKindLabel(value: string, locale: Locale): string {
  return label(CREDENTIAL_KIND_LABELS, value, locale);
}

const IDENTIFIER_WORDS: Record<string, string> = {
  acp: "ACP",
  ai: "AI",
  api: "API",
  cli: "CLI",
  codex: "Codex",
  deepseek: "DeepSeek",
  http: "HTTP",
  mcp: "MCP",
  mgmt: "Management",
  openai: "OpenAI",
  preview: "Agent preview",
  sdk: "SDK",
  svc: "Service",
  ui: "UI",
};

function withoutOpaqueSuffix(value: string): string {
  const uuid = value.match(/^(.+?)-[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i);
  if (uuid) return uuid[1];
  const generated = value.match(/^(.+?)-(?:[0-9]{10,}|[0-9a-f]{16,})$/i);
  return generated?.[1] ?? value;
}

/** Turn a user-chosen slug into a readable fallback label. Opaque generated
 * identifiers stay behind Technical ID affordances and must not use this path. */
export function identifierLabel(value: string): string {
  const words = withoutOpaqueSuffix(value.trim()).split(/[._-]+/).filter(Boolean);
  if (!words.length) return "";
  return words.map((word, index) => {
    const known = IDENTIFIER_WORDS[word.toLowerCase()];
    if (known) return known;
    const lower = word.toLowerCase();
    return index === 0 ? lower.replace(/^./, (first) => first.toUpperCase()) : lower;
  }).join(" ");
}

export function sessionDisplayTitle(
  title: string | null | undefined,
  agentId: string | null | undefined,
  locale: Locale,
): string {
  const fallback = agentId?.startsWith("preview-")
    ? textForLocale(locale, "Agent preview")
    : textForLocale(locale, "Untitled Session");
  return entityDisplayTitle(title, fallback);
}

/** Preferred human label for an entity. Generated ids never become the primary
 * name merely because optional display metadata is absent. */
export function entityDisplayName(preferred: string | null | undefined, fallback: string): string {
  const value = preferred?.trim();
  if (!value) return fallback;
  return !value.includes(" ") && /[._-]/.test(value) ? identifierLabel(value) : value;
}

/** Collapse mechanically composed titles such as `Assistant · Assistant`
 * without rewriting meaningful multi-part task names. */
export function entityDisplayTitle(preferred: string | null | undefined, fallback: string): string {
  const title = entityDisplayName(preferred, fallback);
  return title.split(/\s*·\s*/).filter((part, index, parts) => (
    index === 0 || part.localeCompare(parts[index - 1], undefined, { sensitivity: "accent" }) !== 0
  )).join(" · ");
}

export function dateTimeLabel(value: string | number | null | undefined, locale: Locale): string {
  if (value == null || value === "") return "—";
  const date = new Date(value);
  return Number.isNaN(date.valueOf())
    ? String(value)
    : new Intl.DateTimeFormat(localeTag(locale), {
        dateStyle: "medium",
        timeStyle: "short",
      }).format(date);
}
