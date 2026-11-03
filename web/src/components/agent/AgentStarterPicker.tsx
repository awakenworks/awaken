// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: One optional template picker patches the original draft, never publishes or starts work.
import { useState } from "react";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { STARTERS } from "../../lib/agent-starters";
import { Pill } from "../ui";
import type { AgentStarterDraft } from "./useAgentStarterDraft";

export default function AgentStarterPicker({ draft, ready }: { draft: AgentStarterDraft; ready: boolean }) {
  useTranslationUpdates();
  const [open, setOpen] = useState(false);
  return <details open={open} onToggle={(event) => setOpen(event.currentTarget.open)} style={{ marginBottom: 12 }}>
    <summary>{uiText("Start from a template")}</summary>
    <p className="hint">{uiText("Templates update this draft's prompt and suggested capabilities. Advanced configuration is preserved.")}</p>
    <div className="template-grid">{STARTERS.map((template) => <button key={template.id} className="template-card"
      disabled={!ready} data-selected={draft.selectedTemplate === template.id} onClick={() => draft.applyTemplate(template)}>
      <strong>{template.title}</strong><span>{template.description}</span><small className="mut">{template.requirement}</small>
      {template.exampleResult && <small className="mut">{uiText("Illustrative example result")}: {template.exampleResult}</small>}
      {template.outcome && <Pill tone="info">{uiText("Outcome-checked")}</Pill>}
    </button>)}</div>
  </details>;
}
