// @formal surface requirement=runtime.workflow_extension.workflow_state
// @formal reason: The state-machine editor accepts user-authored workflow transitions; the UI does not
// @formal reason: prove their execution.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { Plus, X } from "@awaken/ui/icons";
import { Button, Card, StatusPill } from "@awaken/ui/core";
// Visual editor for the generic runtime State Machine DSL. The UI follows the
// execution model: identify the instance, choose a trigger/guard, then configure
// the state update and optional effect. Raw JSON remains the lossless escape hatch.

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import StateDiagram from "./StateDiagram";
import { SchemaForm } from "../ui";
import AgentInlineAssist, { normalizeSingleFieldProposal, parseStateMachineMachines } from "./AgentInlineAssist";
import {
  PRESETS,
  asSmConfig,
  type SmConfig,
  type SmMachine,
  type SmTransition,
  fromList,
  triggerKind,
  triggerText,
  withTriggerKind,
} from "./state-machine-presets";

const inp = { className: "input", style: { height: 30 } } as const;

export default function StateMachineEditor({
  value,
  onChange,
  onOpenSource,
  onValidityChange,
}: {
  value: unknown;
  onChange: (next: SmConfig) => void;
  onOpenSource: () => void;
  onValidityChange?: (valid: boolean) => void;
}) {
  useTranslationUpdates();
  const cfg = asSmConfig(value);
  const [fieldValidity, setFieldValidity] = useState<Record<string, boolean>>({});
  const fieldsValid = Object.values(fieldValidity).every(Boolean);
  const reported = useRef<boolean | undefined>(undefined);
  useLayoutEffect(() => {
    if (reported.current === fieldsValid) return;
    reported.current = fieldsValid; onValidityChange?.(fieldsValid);
  }, [fieldsValid, onValidityChange]);
  const reportField = (key: string, valid: boolean) => setFieldValidity((current) => current[key] === valid ? current : { ...current, [key]: valid });
  const [transitionsExpanded, setTransitionsExpanded] = useState(false);

  const setMachine = (index: number, machine: SmMachine | null) => {
    const machines = cfg.machines.slice();
    if (machine) machines[index] = machine;
    else machines.splice(index, 1);
    onChange({ ...cfg, machines });
  };
  const addPreset = (machine: SmMachine) =>
    onChange({ ...cfg, machines: [...cfg.machines, structuredClone(machine)] });


  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 12 }}>
      <div
        style={{
          padding: "10px 12px",
          borderRadius: 8,
          background: "color-mix(in srgb, var(--agent) 8%, var(--surface))",
          boxShadow: "inset 3px 0 0 var(--agent)",
        }}
      >
        <div style={{ fontWeight: 650, fontSize: 13 }}>
          {uiText("Control agent behavior as data")}
        </div>
        <div className="mut" style={{ fontSize: 12, marginTop: 3, lineHeight: 1.5 }}>
          {uiText("Gate a tool before it runs, update durable state from tool results or runtime facts, and inject request-only reminders without polluting the transcript.")}
        </div>
      </div>

      <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
        <span className="mut" style={{ fontSize: 12 }}>
          {uiText("Choose an intent:")}
        </span>
        {PRESETS.map((preset) => (
          <Button
            key={preset.key}
            variant="ghost"
            style={{ height: 28 }}
            title={uiText("{value0} {value1}", { values: { value0: preset.hint, value1: preset.value } })}
            onClick={() => addPreset(preset.machine)}
          >
            <Plus /> {preset.label}
          </Button>
        ))}
        <Button variant="ghost" style={{ height: 28, marginInlineStart: "auto" }} onClick={onOpenSource}>
          {"{}"} {uiText("JSON")}
        </Button>
        <Button variant="ghost" style={{ height: 28 }} onClick={() => setTransitionsExpanded((expanded) => !expanded)}>
          {(transitionsExpanded ? uiText("Collapse transitions") : uiText("Expand transitions"))}
        </Button>
      </div>

      <AgentInlineAssist<"state_machine">
        kind="state_machine"
        targetField="state_machine"
        current={{ existing_machines: cfg.machines.map((machine) => machine.name), state_machine: JSON.stringify(cfg, null, 2) }}
        values={{ state_machine: JSON.stringify(cfg, null, 2) }}
        inlinePrompt={{
          placeholder: uiText("Describe a workflow rule (e.g. Read file before writing it)"),
          submitLabel: uiText("Generate"),
          ariaLabel: uiText("Generate state machine rule"),
        }}
        normalizeProposal={(proposal) => normalizeSingleFieldProposal(proposal, "state_machine", uiText("State machine"), ["config", "dsl"])}
        renderPreviewExtra={(proposal) => {
          const patch = proposal.patches.find((item) => item.field === "state_machine");
          const machines = patch ? parseStateMachineMachines(patch.after) : null;
          if (!machines || machines.length === 0) return null;
          return (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              {machines.map((machine, idx) => (
                <div
                  key={`${machine.name}-${idx}`}
                  style={{ background: "var(--surface)", borderRadius: 8, boxShadow: "inset 0 0 0 1px var(--line)", padding: 6 }}
                >
                  <div className="mut mono" style={{ fontSize: 11, marginBottom: 4 }}>{machine.name}</div>
                  <StateDiagram machine={machine} />
                </div>
              ))}
            </div>
          );
        }}
        onApply={(applied) => {
          if (!applied.state_machine) return;
          const generated = parseStateMachineMachines(applied.state_machine);
          if (!generated || generated.length === 0) return;
          onChange({ ...cfg, machines: [...cfg.machines, ...generated.map((machine) => structuredClone(machine))] });
        }}
        onUndo={(previous) => {
          if (!previous.state_machine) return;
          try {
            onChange(asSmConfig(JSON.parse(previous.state_machine)));
          } catch {
            // Keep current state-machine config if previous snapshot cannot be parsed.
          }
        }}
        copilotContext={{
          buildMessage: ({ error }) =>
            `Help design a state_machine plugin rule for this Agent.${error ? ` Inline assist note: ${error}` : ""}`,
        }}
      />

      {cfg.machines.length === 0 && (
        <span className="mut" style={{ fontSize: 12 }}>
          {uiText("No machine yet. Start with an intent above; every generated field remains editable.")}
        </span>
      )}

      {cfg.machines.map((machine, index) => (
        <MachineEditor
          key={index}
          machine={machine}
          transitionsExpanded={transitionsExpanded}
          onChange={(next) => setMachine(index, next)}
          onRemove={() => setMachine(index, null)} canRemove={fieldsValid}
          onFieldValidityChange={(key, valid) => reportField(`${index}/${key}`, valid)}
        />
      ))}

      <ContinuationEditor config={cfg} onChange={onChange} />
    </div>
  );
}

function MachineEditor({
  machine,
  transitionsExpanded,
  onChange,
  onRemove,
  canRemove,
  onFieldValidityChange,
}: {
  machine: SmMachine;
  transitionsExpanded: boolean;
  onChange: (machine: SmMachine) => void;
  onRemove: () => void;
  canRemove: boolean;
  onFieldValidityChange: (key: string, valid: boolean) => void;
}) {
  useTranslationUpdates();
  const setTransition = (index: number, transition: SmTransition | null) => {
    const transitions = machine.transitions.slice();
    if (transition) transitions[index] = transition;
    else transitions.splice(index, 1);
    onChange({ ...machine, transitions });
  };
  const addTransition = () =>
    onChange({
      ...machine,
      transitions: [
        ...machine.transitions,
        { on: "*", from: machine.initial, to: machine.initial },
      ],
    });

  return (
    <Card style={{ padding: "12px 14px", display: "flex", flexDirection: "column", gap: 10 }}>
      <div className="row" style={{ justifyContent: "space-between", gap: 8 }}>
        <div>
          <div style={{ fontWeight: 650, fontSize: 13 }}>{uiText("1 · Instance, lifetime & concurrency")}</div>
          <div className="mut" style={{ fontSize: 11, marginTop: 2 }}>
            {(machine.scope === "run" ? uiText("Reset when a new run starts") : uiText("Persist across runs in this thread"))}
          </div>
        </div>
        <Button variant="ghost" aria-label={uiText("Remove state machine")} disabled={!canRemove} style={{ height: 26 }} onClick={onRemove}><X /></Button>
      </div>

      <div className="row" style={{ gap: 7, flexWrap: "wrap" }}>
        <Labeled label={uiText("Machine")}>
          <input {...inp} style={{ ...inp.style, width: 160 }} value={machine.name} onChange={(e) => onChange({ ...machine, name: e.target.value })} />
        </Labeled>
        <Labeled label={uiText("Scope")}>
          <select className="ui-input mono" style={{ height: 30 }} value={machine.scope ?? "thread"} onChange={(e) => onChange({ ...machine, scope: e.target.value as "thread" | "run" })}>
            <option value="thread">{uiText("Thread")}</option>
            <option value="run">{uiText("Run")}</option>
          </select>
        </Labeled>
        <Labeled label={uiText("Instance key")}>
          <input {...inp} style={{ ...inp.style, width: 135 }} placeholder={uiText("{file_path}")} value={machine.key ?? ""} onChange={(e) => onChange({ ...machine, key: e.target.value || undefined })} />
        </Labeled>
        <Labeled label={uiText("Normalize")}>
          <select className="ui-input mono" style={{ height: 30 }} value={machine.key_normalizer ?? "none"} onChange={(e) => onChange({ ...machine, key_normalizer: e.target.value as SmMachine["key_normalizer"] })}>
            {['none', 'trim', 'lowercase', 'path', 'url'].map((value) => <option key={value}>{value}</option>)}
          </select>
        </Labeled>
        <Labeled label={uiText("Initial")}>
          <input {...inp} style={{ ...inp.style, width: 90 }} value={machine.initial} onChange={(e) => onChange({ ...machine, initial: e.target.value })} />
        </Labeled>
        <Labeled label={uiText("Terminal")}>
          <input {...inp} style={{ ...inp.style, width: 120 }} placeholder={uiText("done, idle")} value={(machine.terminal ?? []).join(", ")} onChange={(e) => onChange({ ...machine, terminal: splitList(e.target.value) })} />
        </Labeled>
        <Labeled label={uiText("No result matched")}>
          <input {...inp} style={{ ...inp.style, width: 125 }} placeholder={uiText("stay (default)")} value={machine.on_unmatched ?? ""} onChange={(e) => onChange({ ...machine, on_unmatched: e.target.value || undefined })} />
        </Labeled>
        <label className="row mut" style={{ gap: 5, fontSize: 11, alignSelf: "flex-end", height: 30 }}>
          <input type="checkbox" checked={machine.strict ?? false} onChange={(e) => onChange({ ...machine, strict: e.target.checked || undefined })} />
          {uiText("deny unmatched tools")}
        </label>
      </div>

      <div className="mut" role="note" style={{ fontSize: 11, lineHeight: 1.5, padding: "8px 10px", borderRadius: 8, background: "var(--soft)" }}>
        <strong style={{ color: "var(--fg)" }}>{uiText("Concurrency boundary")}: </strong>
        {(machine.key ? uiText("Matching calls with the same rendered {value0} run serially; different keys may run in parallel. Edit Scope and Instance key above to change that boundary.", { values: { value0: machine.key } }) : uiText("This machine has one shared instance, so all matching calls run serially. Set an Instance key to allow independent resources to run in parallel."))}
      </div>

      <div style={{ background: "var(--surface)", borderRadius: 8, boxShadow: "inset 0 0 0 1px var(--line)", padding: 6 }}>
        <StateDiagram machine={machine} />
      </div>

      <div>
        <div style={{ fontWeight: 650, fontSize: 13 }}>{uiText("2 · Trigger, guard & effect")}</div>
        <div className="mut" style={{ fontSize: 11, marginTop: 2 }}>
          {uiText("Tool violations gate before execution. Result transitions run after execution. Events update atomically.")}
        </div>
      </div>
      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        {machine.transitions.map((transition, index) => (
          <TransitionRow
            key={index}
            transition={transition}
            expanded={transitionsExpanded}
            onChange={(next) => setTransition(index, next)}
            onRemove={() => setTransition(index, null)} canRemove={canRemove}
            onFieldValidityChange={(key, valid) => onFieldValidityChange(`${index}/${key}`, valid)}
          />
        ))}
        <Button variant="ghost" style={{ alignSelf: "flex-start", height: 28 }} onClick={addTransition}>
          <Plus /> {uiText("Transition")}
        </Button>
      </div>
    </Card>
  );
}

function TransitionRow({
  transition,
  expanded,
  onChange,
  onRemove,
  canRemove,
  onFieldValidityChange,
}: {
  transition: SmTransition;
  expanded: boolean;
  onChange: (transition: SmTransition) => void;
  onRemove: () => void;
  canRemove: boolean;
  onFieldValidityChange: (key: string, valid: boolean) => void;
}) {
  useTranslationUpdates();
  const kind = triggerKind(transition.on);
  const emit = transition.emit;
  const whenStatus = typeof transition.when === "string" ? transition.when : transition.when?.status;
  const whenContent = typeof transition.when === "object" ? transition.when.content : undefined;
  const [open, setOpen] = useState(expanded);
  useEffect(() => setOpen(expanded), [expanded]);

  return (
    <details open={open} onToggle={(event) => setOpen(event.currentTarget.open)} style={{ borderRadius: 8, background: "var(--soft)", padding: "9px 10px" }}>
      <summary style={{ cursor: "pointer", fontSize: 12 }}>
        <span className="mono">{kind}:{triggerText(transition.on) || "*"}</span>
        <span className="mut"> · {fromList(transition.from).join(", ")} → {transition.to}</span>
        {transition.emit && <StatusPill tone="neutral" style={{ marginInlineStart: 6 }}>{uiText("reminder")}</StatusPill>}
      </summary>
      <div style={{ display: "flex", flexDirection: "column", gap: 7, marginTop: 8 }}>
      <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
          <select aria-label={uiText("Trigger type")} className="ui-input mono" style={{ height: 30, width: 92 }} value={kind} onChange={(e) => onChange(withTriggerKind(transition, e.target.value as "tool" | "event"))}>
          <option value="tool">{uiText("Tool")}</option>
          <option value="event">{uiText("Event")}</option>
        </select>
        <input
          {...inp}
          className="ui-input mono"
          style={{ ...inp.style, flex: 1, minWidth: 190 }}
          placeholder={(kind === "tool" ? uiText("write(file_path ~ \"*\")") : uiText("step.before_inference"))}
          value={triggerText(transition.on)}
          onChange={(e) => onChange({ ...transition, on: kind === "tool" ? e.target.value : { event: e.target.value } })}
        />
        <input {...inp} className="ui-input mono" style={{ ...inp.style, width: 130 }} placeholder={uiText("from: a, b")} value={fromList(transition.from).join(", ")} onChange={(e) => onChange({ ...transition, from: splitList(e.target.value) })} />
        <span className="mut">→</span>
        <input {...inp} className="ui-input mono" style={{ ...inp.style, width: 100 }} placeholder="to" value={transition.to} onChange={(e) => onChange({ ...transition, to: e.target.value })} />
        <span className="ui-status-pill" style={{ fontSize: 10 }}>
          {(kind === "tool" ? uiText("pre + post") : uiText("atomic fact"))}
        </span>
        <Button variant="ghost" aria-label={uiText("Remove transition")} disabled={!canRemove} style={{ height: 26 }} onClick={onRemove}><X /></Button>
      </div>

      {kind === "tool" && (
        <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
          <span className="mut" style={{ fontSize: 11, width: 72 }}>{uiText("Before run")}</span>
          <select aria-label={uiText("Before run action")} className="ui-input mono" style={{ height: 28 }} value={transition.on_violation?.action ?? ""} onChange={(e) => onChange({ ...transition, on_violation: e.target.value ? { action: e.target.value as "deny" | "ask" | "warn", reason: transition.on_violation?.reason } : undefined })}>
            <option value="">{uiText("allow")}</option>
            <option value="deny">{uiText("Deny")}</option>
            <option value="ask">{uiText("Ask")}</option>
            <option value="warn">{uiText("Warn")}</option>
          </select>
          {transition.on_violation && (
            <input {...inp} style={{ ...inp.style, flex: 1, minWidth: 220, height: 28 }} placeholder={uiText("Reason shown to the model") } value={transition.on_violation.reason ?? ""} onChange={(e) => onChange({ ...transition, on_violation: { ...transition.on_violation!, reason: e.target.value || undefined } })} />
          )}
        </div>
      )}

      <details>
        <summary className="mut" style={{ fontSize: 11, cursor: "pointer" }}>
          {uiText("Conditions & durable update")}
        </summary>
        <div style={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(210px, 1fr))", gap: 7, marginTop: 7 }}>
          {kind === "tool" && (
            <div className="row" style={{ gap: 6 }}>
              <select className="ui-input mono" style={{ height: 28, flex: 1 }} value={whenStatus ?? ""} onChange={(e) => onChange({ ...transition, when: e.target.value || whenContent ? { status: e.target.value || undefined, content: whenContent } : undefined })}>
                <option value=""><UiText message="when: success (default)" /></option>
                <option value="success"><UiText message="when: success" /></option>
                <option value="error"><UiText message="when: error" /></option>
                <option value="any"><UiText message="when: any" /></option>
              </select>
              <input {...inp} style={{ ...inp.style, flex: 1, height: 28 }} placeholder={uiText("result content glob")} value={whenContent ?? ""} onChange={(e) => onChange({ ...transition, when: e.target.value || whenStatus ? { status: whenStatus, content: e.target.value || undefined } : undefined })} />
            </div>
          )}
          <JsonObjectField onValidityChange={(valid) => onFieldValidityChange("counters", valid)} label={uiText("Counter guards")} value={transition.counters} placeholder={"{\"steps\":{\"gte\":3}}"} onChange={(counters) => onChange({ ...transition, counters })} />
          <JsonObjectField onValidityChange={(valid) => onFieldValidityChange("capture", valid)} label={uiText("Capture data")} value={transition.update?.capture} placeholder={"{\"summary\":\"{event.data.summary}\"}"} onChange={(capture) => onChange({ ...transition, update: compactUpdate({ ...transition.update, capture }) })} />
          <input {...inp} style={{ ...inp.style, height: 28 }} placeholder={uiText("increment: steps, retries")} value={(transition.update?.increment ?? []).join(", ")} onChange={(e) => onChange({ ...transition, update: compactUpdate({ ...transition.update, increment: splitList(e.target.value) }) })} />
          <input {...inp} style={{ ...inp.style, height: 28 }} placeholder={uiText("reset: steps")} value={(transition.update?.reset ?? []).join(", ")} onChange={(e) => onChange({ ...transition, update: compactUpdate({ ...transition.update, reset: splitList(e.target.value) }) })} />
        </div>
      </details>

      <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
        <span className="mut" style={{ fontSize: 11, width: 72 }}>{uiText("Reminder")}</span>
        <input {...inp} style={{ ...inp.style, flex: 1, minWidth: 240, height: 28 }} placeholder={uiText("Optional message to the model")} value={emit?.content ?? ""} onChange={(e) => onChange({ ...transition, emit: e.target.value ? { ...emit, target: kind === "event" ? "context" : emit?.target ?? "suffix_system", content: e.target.value } : undefined })} />
        {emit && (
          <>
            <select aria-label={uiText("Reminder target")} className="ui-input mono" style={{ height: 28 }} value={kind === "event" ? "context" : emit.target ?? "suffix_system"} disabled={kind === "event"} onChange={(e) => onChange({ ...transition, emit: { ...emit, target: e.target.value as NonNullable<typeof emit.target> } })}>
              <option value="context">{uiText("Context")}</option>
              <option value="system">{uiText("System")}</option>
              <option value="suffix_system">{uiText("System suffix")}</option>
              <option value="session">{uiText("Session")}</option>
              <option value="conversation">{uiText("Conversation")}</option>
            </select>
            <input {...inp} type="number" min={0} style={{ ...inp.style, width: 118, height: 28 }} placeholder={uiText("cooldown steps")} title={uiText("Completed inference steps between reminders")} value={emit.cooldown_steps ?? ""} onChange={(e) => onChange({ ...transition, emit: { ...emit, cooldown_steps: Number(e.target.value) || 0 } })} />
            <select aria-label={uiText("Reminder role")} className="ui-input mono" style={{ height: 28 }} value={emit.role ?? ""} onChange={(e) => onChange({ ...transition, emit: { ...emit, role: (e.target.value || undefined) as typeof emit.role } })}>
              <option value="">{uiText("default role")}</option>
              <option value="user">{uiText("User")}</option>
              <option value="assistant">{uiText("Assistant")}</option>
            </select>
          </>
        )}
      </div>
      </div>
    </details>
  );
}

function ContinuationEditor({ config, onChange }: { config: SmConfig; onChange: (next: SmConfig) => void }) {
  useTranslationUpdates();
  return (
    <Card style={{ padding: "10px 12px" }}>
      <div style={{ fontWeight: 650, fontSize: 13 }}>{uiText("3 · Completion constraint")}</div>
      <div className="mut" style={{ fontSize: 11, marginTop: 2 }}>
        {uiText("Optionally continue while a materialized instance has not reached a terminal state.")}
      </div>
      <div className="row" style={{ gap: 8, marginTop: 7 }}>
        <input {...inp} type="number" min={0} style={{ ...inp.style, width: 100 }} placeholder={uiText("max: 0")} value={config.continuation?.max_continuations ?? ""} onChange={(e) => onChange({ ...config, continuation: { ...config.continuation, max_continuations: Number(e.target.value) || 0 } })} />
        <input {...inp} style={{ ...inp.style, flex: 1 }} placeholder={uiText("Continue message; {summary} = incomplete instances")} value={config.continuation?.message ?? ""} onChange={(e) => onChange({ ...config, continuation: { ...config.continuation, message: e.target.value || undefined } })} />
      </div>
    </Card>
  );
}

function JsonObjectField<T extends Record<string, unknown>>({ label, value, placeholder, onChange, onValidityChange }: {
  label: string; value?: T; placeholder: string; onChange: (value: T | undefined) => void; onValidityChange: (valid: boolean) => void;
}) {
  return <div title={placeholder}><SchemaForm presentation="source" schema={{ type: ["object", "null"], title: label }} value={value}
    onChange={(next) => onChange(next === null ? undefined : next as T)} onValidityChange={onValidityChange} /></div>;
}

function Labeled({ label, children }: { label: string; children: ReactNode }) {
  useTranslationUpdates();
  return <label style={{ display: "flex", flexDirection: "column", gap: 3, fontSize: 12, color: "var(--fg2)" }}>{label}{children}</label>;
}

function compactUpdate(update: SmTransition["update"]): SmTransition["update"] {
  if (!update) return undefined;
  const capture = update.capture && Object.keys(update.capture).length ? update.capture : undefined;
  const increment = update.increment?.length ? update.increment : undefined;
  const reset = update.reset?.length ? update.reset : undefined;
  return capture || increment || reset ? { capture, increment, reset } : undefined;
}

function splitList(value: string): string[] {
  return value.split(",").map((part) => part.trim()).filter(Boolean);
}
