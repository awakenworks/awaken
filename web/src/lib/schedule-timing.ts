// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: Pure visual schedule and proposal merge helpers; server-side cron parsing remains authoritative.
// Pure visual schedule <-> 5-field POSIX cron helpers and owner-takeover form merge.
// Zero network, storage, or browser side effects.

import { textForLocale } from "../i18n";
import type { Locale } from "./app-state";
import { localeTag } from "./format";
import type { AssistantDeploymentProposal } from "./assistant-events";

function cronTime(hour: number, minute: number, locale: Locale): string {
  return new Intl.DateTimeFormat(localeTag(locale), {
    hour: "numeric",
    minute: "2-digit",
    hour12: locale === "en",
    timeZone: "UTC",
  }).format(new Date(Date.UTC(2026, 0, 1, hour, minute)));
}

/** Present the common schedules Awaken creates without hiding their exact cron.
 * Unusual expressions remain explicitly identified as cron instead of being
 * guessed into an inaccurate promise. */
export function cronScheduleLabel(expression: string, locale: Locale): string {
  const fields = expression.trim().split(/\s+/);
  if (fields.length !== 5) return textForLocale(locale, "Custom cron schedule");
  const [minuteText, hourText, dayOfMonth, month, dayOfWeek] = fields;
  const minute = Number(minuteText);
  const hour = Number(hourText);
  if (minuteText.startsWith("*/") && hourText === "*" && dayOfMonth === "*" && month === "*" && dayOfWeek === "*") {
    const interval = Number(minuteText.slice(2));
    if (Number.isInteger(interval) && interval > 0) {
      return textForLocale(locale, "Every {value0} minutes", { values: { value0: interval } });
    }
  }
  if (!Number.isInteger(minute) || minute < 0 || minute > 59 || !Number.isInteger(hour) || hour < 0 || hour > 23) {
    return textForLocale(locale, "Custom cron schedule");
  }
  if (dayOfMonth !== "*" || month !== "*") return textForLocale(locale, "Custom cron schedule");
  const time = cronTime(hour, minute, locale);
  if (dayOfWeek === "*") return textForLocale(locale, "Every day at {value0}", { values: { value0: time } });
  if (dayOfWeek === "1-5") return textForLocale(locale, "Weekdays at {value0}", { values: { value0: time } });
  const weekday = Number(dayOfWeek) === 7 ? 0 : Number(dayOfWeek);
  if (Number.isInteger(weekday) && weekday >= 0 && weekday <= 6) {
    const day = new Intl.DateTimeFormat(localeTag(locale), {
      weekday: locale === "zh" ? "short" : "long", timeZone: "UTC",
    }).format(new Date(Date.UTC(2026, 0, 4 + weekday)));
    return textForLocale(locale, "Every {value0} at {value1}", { values: { value0: day, value1: time } });
  }
  return textForLocale(locale, "Custom cron schedule");
}

export type ScheduleFrequency = "daily" | "weekdays" | "weekly" | "monthly";

export interface ParsedScheduleTiming {
  readonly frequency: ScheduleFrequency;
  readonly time: string;
  readonly days: readonly number[];
  readonly day: number;
}

export interface DeploymentFormDraft {
  readonly name: string;
  readonly agentId: string;
  readonly environmentId: string | null;
  readonly expression: string;
  readonly timezone: string;
  readonly message: string;
}

export type DeploymentDraftField = "name" | "agentId" | "environmentId" | "expression" | "timezone" | "message";

export function localScheduleTimezone(): string {
  try {
    const resolved = Intl.DateTimeFormat().resolvedOptions().timeZone;
    return resolved && resolved.trim().length > 0 ? resolved : "UTC";
  } catch {
    return "UTC";
  }
}

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

function parseWeekdayList(field: string): number[] | null {
  const tokens = field.split(",");
  if (tokens.length === 0) return null;
  const days = new Set<number>();
  for (const token of tokens) {
    if (!/^[0-7]$/.test(token)) return null;
    const num = Number(token);
    days.add(num === 7 ? 0 : num);
  }
  return [...days].sort((a, b) => a - b);
}

/** Parse standard 5-field POSIX cron into visual controls. Returns null for
 * custom/interval expressions so Advanced timing displays them honestly. */
export function scheduleTiming(expression: string): ParsedScheduleTiming | null {
  const fields = expression.trim().split(/\s+/);
  if (fields.length !== 5) return null;
  const [minuteText, hourText, dayOfMonth, month, dayOfWeek] = fields;
  if (!/^\d{1,2}$/.test(minuteText) || !/^\d{1,2}$/.test(hourText) || month !== "*") return null;
  const minute = Number(minuteText);
  const hour = Number(hourText);
  if (!Number.isInteger(minute) || minute < 0 || minute > 59 || !Number.isInteger(hour) || hour < 0 || hour > 23) {
    return null;
  }
  const time = `${pad2(hour)}:${pad2(minute)}`;
  if (dayOfMonth === "*" && dayOfWeek === "*") {
    return { frequency: "daily", time, days: [1, 2, 3, 4, 5], day: 1 };
  }
  if (dayOfMonth === "*" && dayOfWeek === "1-5") {
    return { frequency: "weekdays", time, days: [1, 2, 3, 4, 5], day: 1 };
  }
  if (dayOfMonth === "*") {
    const days = parseWeekdayList(dayOfWeek);
    if (days && days.length > 0) {
      return { frequency: "weekly", time, days, day: 1 };
    }
    return null;
  }
  if (dayOfWeek === "*" && /^\d{1,2}$/.test(dayOfMonth)) {
    const day = Number(dayOfMonth);
    if (Number.isInteger(day) && day >= 1 && day <= 28) {
      return { frequency: "monthly", time, days: [1], day };
    }
  }
  return null;
}

/** Build a canonical 5-field POSIX cron expression from visual controls. */
export function scheduleExpression(
  frequency: ScheduleFrequency,
  time: string,
  day = 1,
  days: readonly number[] = [1],
): string | null {
  const match = time.trim().match(/^(\d{1,2}):(\d{2})$/);
  if (!match) return null;
  const hour = Number(match[1]);
  const minute = Number(match[2]);
  if (!Number.isInteger(hour) || hour < 0 || hour > 23 || !Number.isInteger(minute) || minute < 0 || minute > 59) {
    return null;
  }
  if (frequency === "daily") return `${minute} ${hour} * * *`;
  if (frequency === "weekdays") return `${minute} ${hour} * * 1-5`;
  if (frequency === "weekly") {
    const normalized = [...new Set(days.filter((d) => Number.isInteger(d) && d >= 0 && d <= 6))].sort((a, b) => a - b);
    if (normalized.length === 0) return null;
    return `${minute} ${hour} * * ${normalized.join(",")}`;
  }
  const clampedDay = Math.min(28, Math.max(1, Math.trunc(day)));
  return `${minute} ${hour} ${clampedDay} * *`;
}

/** Merge a read-only Assistant deployment proposal into the modal form while
 * preserving any field the operator manually edited (owner-takeover). */
export function mergeDeploymentProposal(
  current: DeploymentFormDraft,
  proposal: AssistantDeploymentProposal,
  ownedFields: ReadonlySet<DeploymentDraftField>,
  publishedAgentIds: ReadonlySet<string>,
): {
  draft: DeploymentFormDraft;
  applied: DeploymentDraftField[];
  skippedOwned: DeploymentDraftField[];
  agentPublished: boolean;
} {
  const applied: DeploymentDraftField[] = [];
  const skippedOwned: DeploymentDraftField[] = [];
  let name = current.name;
  let agentId = current.agentId;
  let environmentId = current.environmentId;
  let expression = current.expression;
  let timezone = current.timezone;
  let message = current.message;

  const tryApply = (field: DeploymentDraftField, apply: () => void) => {
    if (ownedFields.has(field)) {
      skippedOwned.push(field);
      return;
    }
    apply();
    applied.push(field);
  };

  tryApply("name", () => { name = proposal.name; });
  const agentPublished = publishedAgentIds.has(proposal.agent);
  if (agentPublished) {
    tryApply("agentId", () => { agentId = proposal.agent; });
  }
  tryApply("environmentId", () => { environmentId = proposal.environmentId; });
  tryApply("expression", () => { expression = proposal.expression; });
  tryApply("timezone", () => { timezone = proposal.timezone; });
  tryApply("message", () => { message = proposal.message; });

  return {
    draft: { name, agentId, environmentId, expression, timezone, message },
    applied,
    skippedOwned,
    agentPublished,
  };
}
