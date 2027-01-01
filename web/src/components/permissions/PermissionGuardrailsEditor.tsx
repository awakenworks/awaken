// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Guardrail rule authoring UI produces strictly narrowing deny/ask checks; the backend
// @formal reason: validates and enforces every rule fail-closed.
import { Plus, ShieldAlert, Sparkles, X, Zap } from "@awaken/ui/icons";
import { Button, Card, Switch } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Pill, TextAreaField, TextField } from "../ui";
import {
  GUARDRAIL_TEMPLATES,
  checkTrackKind,
  type PermissionArgMatcher,
  type PermissionCheckEffect,
  type PermissionCheckRule,
  type PermissionCheckScope,
} from "../../lib/permission-config";

type MatchKind = "contains" | "prefix" | "glob";

function matcherKind(matcher: PermissionArgMatcher): MatchKind {
  if (matcher.prefix !== undefined) return "prefix";
  if (matcher.glob !== undefined) return "glob";
  return "contains";
}

function matcherValue(matcher: PermissionArgMatcher): string {
  return matcher.contains ?? matcher.prefix ?? matcher.glob ?? "";
}

function withMatcherKindAndValue(
  matcher: PermissionArgMatcher,
  kind: MatchKind,
  value: string,
): PermissionArgMatcher {
  const next: PermissionArgMatcher = {
    ...(matcher.key ? { key: matcher.key } : {}),
    case_insensitive: matcher.case_insensitive !== false,
  };
  next[kind] = value;
  return next;
}

export default function PermissionGuardrailsEditor({
  checks,
  onChange,
}: {
  readonly checks: PermissionCheckRule[];
  readonly onChange: (checks: PermissionCheckRule[]) => void;
}) {
  useTranslationUpdates();

  const updateCheck = (index: number, patch: Partial<PermissionCheckRule>) => {
    onChange(checks.map((item, idx) => (idx === index ? { ...item, ...patch } : item)));
  };

  const removeCheck = (index: number) => {
    onChange(checks.filter((_, idx) => idx !== index));
  };

  const addTemplate = (templateRule: PermissionCheckRule) => {
    let nextId = templateRule.id;
    let suffix = 2;
    while (checks.some((existing) => existing.id === nextId)) {
      nextId = `${templateRule.id}_${suffix}`;
      suffix += 1;
    }
    onChange([
      ...checks,
      {
        ...templateRule,
        id: nextId,
        match_tools: [...templateRule.match_tools],
        match_args: templateRule.match_args?.map((m) => ({ ...m })),
      },
    ]);
  };

  const addBlankRule = (track: "deterministic" | "semantic") => {
    const id = `guard_${checks.length + 1}`;
    onChange([
      ...checks,
      track === "deterministic"
        ? {
            id,
            match_tools: ["bash"],
            match_args: [{ key: "command", contains: "", case_insensitive: true }],
            prompt: "",
            effect: "deny",
            scope: "all_allowed",
          }
        : {
            id,
            match_tools: ["bash"],
            match_args: [],
            prompt: "",
            effect: "ask",
            scope: "auto_only",
          },
    ]);
  };

  return (
    <Card style={{ marginTop: 16 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start", gap: 12, flexWrap: "wrap" }}>
        <div>
          <h2 className="section-title" style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <ShieldAlert size={16} aria-hidden="true" />
            {uiText("Guardrail checks")}
          </h2>
          <p className="hint">
            {uiText("Strictly narrowing rules (deny or ask — never allow). Deterministic argument rules run locally in 0ms in every mode; semantic prompts run via your evaluator model.")}
          </p>
        </div>
        <div className="row" style={{ gap: 8 }}>
          <Button variant="ghost" onClick={() => addBlankRule("deterministic")}>
            <Zap size={14} aria-hidden="true" /> {uiText("Add 0ms rule")}
          </Button>
          <Button variant="ghost" onClick={() => addBlankRule("semantic")}>
            <Sparkles size={14} aria-hidden="true" /> {uiText("Add AI rule")}
          </Button>
        </div>
      </div>

      <div className="row" style={{ gap: 6, flexWrap: "wrap", marginTop: 10 }}>
        <span className="mut" style={{ fontSize: 12, alignSelf: "center" }}>
          {uiText("One-click templates:")}
        </span>
        {GUARDRAIL_TEMPLATES.map((tpl) => (
          <Button
            key={tpl.id}
            variant="ghost"
            onClick={() => addTemplate(tpl.rule)}
            style={{ height: 26, fontSize: 12 }}
          >
            <Plus size={12} aria-hidden="true" /> {uiText(tpl.label)}
          </Button>
        ))}
      </div>

      {checks.length === 0 ? (
        <p className="mut" style={{ marginTop: 14 }}>
          {uiText("No Workspace guardrail checks configured yet. Pick a template above or add a 0ms deterministic rule to protect sensitive commands and files.")}
        </p>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: 12, marginTop: 14 }}>
          {checks.map((rule, index) => {
            const track = checkTrackKind(rule);
            const matchers = rule.match_args ?? [];
            return (
              <div className="agent-config-card" key={`${index}-${rule.id}`} style={{ padding: 14 }}>
                <div className="row" style={{ justifyContent: "space-between", alignItems: "center", marginBottom: 8 }}>
                  <div className="row" style={{ gap: 6, alignItems: "center" }}>
                    <Pill tone={track === "deterministic" ? "ok" : track === "dual" ? "info" : "neutral"}>
                      {track === "deterministic"
                        ? uiText("0ms Deterministic")
                        : track === "dual"
                          ? uiText("0ms + AI Semantic")
                          : uiText("AI Semantic")}
                    </Pill>
                    <Pill tone={rule.effect === "deny" ? "danger" : "warn"}>
                      {rule.effect === "deny" ? uiText("Deny") : uiText("Ask human")}
                    </Pill>
                    <Pill tone="neutral">
                      {rule.scope === "all_allowed" ? uiText("Applies to all allowed tools") : uiText("Auto tools only")}
                    </Pill>
                  </div>
                  <Button
                    variant="ghost"
                    aria-label={uiText("Remove guardrail {value0}", { values: { value0: rule.id || index + 1 } })}
                    onClick={() => removeCheck(index)}
                  >
                    <X size={14} aria-hidden="true" />
                  </Button>
                </div>

                <div className="row" style={{ gap: 10, alignItems: "flex-end", flexWrap: "wrap" }}>
                  <TextField
                    label={uiText("Rule ID")}
                    mono
                    value={rule.id}
                    onChange={(event) => updateCheck(index, { id: event.target.value })}
                  />
                  <TextField
                    label={uiText("Target tools (comma-separated, * globs)")}
                    mono
                    style={{ flex: 1, minWidth: 200 }}
                    placeholder="bash, mcp__db__*"
                    value={rule.match_tools.join(", ")}
                    onChange={(event) =>
                      updateCheck(index, {
                        match_tools: event.target.value
                          .split(",")
                          .map((part) => part.trim())
                          .filter(Boolean),
                      })
                    }
                  />
                  <label className="ui-field">
                    <span>{uiText("Effect")}</span>
                    <select
                      className="ui-input"
                      value={rule.effect}
                      onChange={(event) =>
                        updateCheck(index, { effect: event.target.value as PermissionCheckEffect })
                      }
                    >
                      <option value="deny">{uiText("Deny (block immediately)")}</option>
                      <option value="ask">{uiText("Ask (require human approval)")}</option>
                    </select>
                  </label>
                  <label className="ui-field">
                    <span>{uiText("Scope")}</span>
                    <select
                      className="ui-input"
                      value={rule.scope}
                      onChange={(event) =>
                        updateCheck(index, { scope: event.target.value as PermissionCheckScope })
                      }
                    >
                      <option value="auto_only">{uiText("Auto tools only")}</option>
                      <option value="all_allowed">{uiText("All allowed tools (hard guardrail)")}</option>
                    </select>
                  </label>
                </div>

                <div className="ui-field" style={{ marginTop: 10 }}>
                  <div className="row" style={{ justifyContent: "space-between", alignItems: "center" }}>
                    <label>{uiText("Deterministic argument matchers (0ms, OR across rows)")}</label>
                    <Button
                      variant="ghost"
                      style={{ height: 24, fontSize: 12 }}
                      onClick={() =>
                        updateCheck(index, {
                          match_args: [...matchers, { key: "", contains: "", case_insensitive: true }],
                        })
                      }
                    >
                      <Plus size={12} aria-hidden="true" /> {uiText("Matcher")}
                    </Button>
                  </div>
                  {matchers.map((matcher, mIdx) => (
                    <div className="row" key={mIdx} style={{ gap: 8, alignItems: "flex-end", marginTop: 6, flexWrap: "wrap" }}>
                      <TextField
                        label={uiText("Arg key (optional)")}
                        mono
                        placeholder="command / path"
                        value={matcher.key ?? ""}
                        onChange={(event) =>
                          updateCheck(index, {
                            match_args: matchers.map((item, idx) =>
                              idx === mIdx ? { ...item, key: event.target.value || undefined } : item,
                            ),
                          })
                        }
                      />
                      <label className="ui-field">
                        <span>{uiText("Match")}</span>
                        <select
                          className="ui-input"
                          value={matcherKind(matcher)}
                          onChange={(event) =>
                            updateCheck(index, {
                              match_args: matchers.map((item, idx) =>
                                idx === mIdx
                                  ? withMatcherKindAndValue(item, event.target.value as MatchKind, matcherValue(item))
                                  : item,
                              ),
                            })
                          }
                        >
                          <option value="contains">{uiText("contains")}</option>
                          <option value="prefix">{uiText("starts with")}</option>
                          <option value="glob">{uiText("glob (* / ?)")}</option>
                        </select>
                      </label>
                      <TextField
                        label={uiText("Pattern")}
                        mono
                        style={{ flex: 1, minWidth: 160 }}
                        placeholder="rm -rf"
                        value={matcherValue(matcher)}
                        onChange={(event) =>
                          updateCheck(index, {
                            match_args: matchers.map((item, idx) =>
                              idx === mIdx
                                ? withMatcherKindAndValue(item, matcherKind(item), event.target.value)
                                : item,
                            ),
                          })
                        }
                      />
                      <label className="ui-field">
                        <span>{uiText("Ignore case")}</span>
                        <Switch
                          checked={matcher.case_insensitive !== false}
                          onChange={(event) =>
                            updateCheck(index, {
                              match_args: matchers.map((item, idx) =>
                                idx === mIdx ? { ...item, case_insensitive: event.target.checked } : item,
                              ),
                            })
                          }
                        />
                      </label>
                      <Button
                        variant="ghost"
                        aria-label={uiText("Remove matcher {value0}", { values: { value0: mIdx + 1 } })}
                        onClick={() =>
                          updateCheck(index, {
                            match_args: matchers.filter((_, idx) => idx !== mIdx),
                          })
                        }
                      >
                        <X size={14} aria-hidden="true" />
                      </Button>
                    </div>
                  ))}
                </div>

                <div className="row" style={{ gap: 10, alignItems: "flex-end", flexWrap: "wrap" }}>
                  <div style={{ flex: 1, minWidth: 240 }}>
                    <TextAreaField
                      label={uiText("Semantic AI prompt (optional when deterministic matchers are set)")}
                      rows={2}
                      placeholder={uiText("e.g. Does this command exfiltrate customer data or modify production?")}
                      value={rule.prompt}
                      onChange={(event) => updateCheck(index, { prompt: event.target.value })}
                    />
                  </div>
                  {rule.prompt.trim().length > 0 ? (
                    <TextField
                      label={uiText("System One threshold")}
                      hint={uiText("0.01..1.00 (default 0.75)")}
                      type="number"
                      step="0.05"
                      min="0.01"
                      max="1"
                      mono
                      placeholder="0.75"
                      value={rule.threshold != null ? String(rule.threshold) : ""}
                      onChange={(event) => {
                        const raw = event.target.value.trim();
                        updateCheck(index, { threshold: raw ? Number(raw) : null });
                      }}
                    />
                  ) : null}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </Card>
  );
}
