// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: Schedule timing controls translate visual fields to POSIX cron syntax; scheduler truth lives on the server.
import { useState } from "react";
import { Button } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { SelectField, TextField } from "../ui";
import { localScheduleTimezone, scheduleExpression, scheduleTiming, type ScheduleFrequency } from "../../lib/schedule-timing";
import AgentInlineAssist, { normalizeScheduleProposal, type ScheduleAssistField } from "../agent/AgentInlineAssist";

const WEEKDAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"] as const;

export default function ScheduleTimingFields({
  expression,
  timezone,
  summary,
  disabled = false,
  onExpression,
  onTimezone,
}: {
  readonly expression: string;
  readonly timezone: string;
  readonly summary: string;
  readonly disabled?: boolean;
  readonly onExpression: (value: string) => void;
  readonly onTimezone: (value: string) => void;
}) {
  useTranslationUpdates();
  const timing = scheduleTiming(expression);
  const [advanced, setAdvanced] = useState(() => !timing);

  const update = (frequency: ScheduleFrequency, time: string, day?: number, days?: readonly number[]) => {
    const next = scheduleExpression(frequency, time, day, days);
    if (next) onExpression(next);
  };

  return (
    <div className="schedule-timing-fields">
      <AgentInlineAssist<ScheduleAssistField>
        kind="schedule_parse"
        current={{ cron: expression, timezone }}
        values={{ expression, timezone }}
        disabled={disabled}
        inlinePrompt={{
          placeholder: uiText("Describe a schedule (e.g. Every weekday at 9:30 AM)"),
          submitLabel: uiText("Parse"),
          ariaLabel: uiText("Natural-language schedule"),
        }}
        normalizeProposal={normalizeScheduleProposal}
        onApply={(applied) => {
          if (applied.expression !== undefined) onExpression(applied.expression);
          if (applied.timezone !== undefined) onTimezone(applied.timezone);
        }}
        onUndo={(previous) => {
          if (previous.expression !== undefined) onExpression(previous.expression);
          if (previous.timezone !== undefined) onTimezone(previous.timezone);
        }}
        copilotContext={{
          buildMessage: ({ error }) =>
            `Help build a cron schedule (current: "${expression}" in ${timezone || "UTC"}).${error ? ` Inline assist note: ${error}` : ""}`,
        }}
      />
      {!advanced && timing ? (
        <div className="schedule-timing-fields__row">
          <SelectField
            label={uiText("Repeat")}
            value={timing.frequency}
            disabled={disabled}
            onChange={(event) => update(event.target.value as ScheduleFrequency, timing.time, timing.day, timing.days)}
          >
            <option value="daily">{uiText("Every day")}</option>
            <option value="weekdays">{uiText("Every weekday")}</option>
            <option value="weekly">{uiText("Every week")}</option>
            <option value="monthly">{uiText("Every month")}</option>
          </SelectField>
          <TextField
            label={uiText("Run at")}
            type="time"
            required
            disabled={disabled}
            value={timing.time}
            onChange={(event) => update(timing.frequency, event.target.value, timing.day, timing.days)}
          />
        </div>
      ) : null}

      {!advanced && timing?.frequency === "weekly" ? (
        <fieldset className="schedule-timing-fields__days" disabled={disabled}>
          <legend>{uiText("Days of week")}</legend>
          <div className="schedule-timing-fields__day-grid">
            {WEEKDAYS.map((label, index) => {
              const checked = timing.days.includes(index);
              return (
                <label key={label} className="schedule-timing-fields__day">
                  <input
                    type="checkbox"
                    checked={checked}
                    disabled={disabled || (timing.days.length === 1 && checked)}
                    onChange={(event) => {
                      const next = event.target.checked
                        ? [...timing.days, index].sort((a, b) => a - b)
                        : timing.days.filter((value) => value !== index);
                      update("weekly", timing.time, timing.day, next);
                    }}
                  />
                  <span>{uiText(label)}</span>
                </label>
              );
            })}
          </div>
        </fieldset>
      ) : null}

      {!advanced && timing?.frequency === "monthly" ? (
        <TextField
          label={uiText("Day of month")}
          type="number"
          min={1}
          max={28}
          disabled={disabled}
          value={String(timing.day)}
          hint={uiText("Choose days 1–28 so the schedule runs every month. Use advanced timing for other rules.")}
          onChange={(event) => update("monthly", timing.time, Number(event.target.value))}
        />
      ) : null}

      <TextField
        label={uiText("Timezone")}
        mono
        disabled={disabled}
        value={timezone}
        onChange={(event) => onTimezone(event.target.value)}
        placeholder="UTC"
        action={
          <Button
            type="button"
            variant="ghost"
            disabled={disabled}
            onClick={() => onTimezone(localScheduleTimezone())}
          >
            {uiText("Use my time zone")}
          </Button>
        }
        hint={uiText("Times use this time zone, including its daylight-saving changes.")}
      />

      <details open={advanced || !timing} onToggle={(event) => setAdvanced(event.currentTarget.open)}>
        <summary>{uiText("Advanced timing")}</summary>
        <div style={{ marginTop: 8 }}>
          <TextField
            label={uiText("Cron expression")}
            mono
            dir="ltr"
            disabled={disabled}
            value={expression}
            onChange={(event) => onExpression(event.target.value)}
            placeholder="0 9 * * 1-5"
          />
        </div>
      </details>

      <span className="mut" style={{ fontSize: 12 }}>
        {summary} · <code>{expression}</code> · {uiText("Each firing creates a separate Session.")}
      </span>
    </div>
  );
}
