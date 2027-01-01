// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Workspace Quickstart: it owns only the choice of starting point and then hands over to
// @formal reason: the existing Agent editor, which keeps authoring and publication where they already
// @formal reason: live. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../i18n";
// Workspace · Quickstart: the "Create an Agent" step of the shared setup journey. It owns only
// the choice of starting point — describe the Agent in plain English, pick a
// Starter, or start blank — and then hands over to the existing Agent editor,
// which remains the single owner of draft state, publication review, and the
// first run. Nothing is created here, so leaving the page loses nothing.

import { Button, Card } from "@awaken/ui/core";
import { useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import QuickstartProgress from "../components/agent/QuickstartProgress";
import { Pill, TextAreaField } from "../components/ui";
import { STARTERS } from "../lib/agent-starters";
import { useModels } from "../lib/useModels";

/** Describing an Agent is the Assistant's existing job: it drafts and persists
 * an unpublished config Agent, then hands the operator to that draft. Seeding
 * its first message keeps one authoring loop instead of a second drafting path
 * that would have to reimplement the same tools. */
export function assistantSeedPath(workspaceId: string, description: string): string {
  const ws = encodeURIComponent(workspaceId || "default");
  return `/w/${ws}/assistant?seed=${encodeURIComponent(description.trim())}`;
}

/** A Starter is carried to the editor by route, not by shared state, so a
 * reload or a shared link reproduces the same seeded draft. */
export function starterDraftPath(workspaceId: string, starterId?: string): string {
  const ws = encodeURIComponent(workspaceId || "default");
  return starterId
    ? `/w/${ws}/agents/new?starter=${encodeURIComponent(starterId)}`
    : `/w/${ws}/agents/new`;
}

export default function QuickstartSurface() {
  useTranslationUpdates();
  const nav = useNavigate();
  const { ws: wsId = "default" } = useParams();
  const [description, setDescription] = useState("");
  const models = useModels();

  const submit = () => {
    const described = description.trim();
    nav(described ? assistantSeedPath(wsId, described) : starterDraftPath(wsId));
  };

  return (
    <div className="quickstart-landing">
      <QuickstartProgress current="agent" completed={models.ready.length ? ["model"] : []} />
      <div className="quickstart-landing-intro">
        <h2 className="section-title">{uiText("What do you want to build?")}</h2>
        <p className="hint">{uiText("Describe the Agent, or pick a starting point. Either way you land in the editor with a draft you can change before anything is published.")}</p>
      </div>
      <Card className="quickstart-step">
        <form
          className="quickstart-landing-form"
          onSubmit={(event) => { event.preventDefault(); submit(); }}
        >
          <TextAreaField
            label={uiText("Describe your Agent")}
            rows={3}
            value={description}
            placeholder={uiText("A support agent that answers questions from our docs and escalates to the on-call channel when it is stuck…")}
            onChange={(event) => setDescription(event.target.value)}
          />
          <div className="row">
            <Button type="submit" variant="primary">
              {uiText("Create agent")}
            </Button>
          </div>
          <span className="mut">{uiText("A description opens the Console Assistant, which drafts the Agent and keeps every change under your review.")}</span>
        </form>
      </Card>
      <div className="template-grid">
        {STARTERS.map((starter) => (
          <button
            key={starter.id}
            className="template-card"
            onClick={() => nav(starterDraftPath(wsId, starter.id))}
          >
            <strong>{starter.title}</strong>
            <span>{starter.description}</span>
            <small className="mut">{starter.requirement}</small>
            {starter.outcome && (
              <Pill tone="info">{uiText("Outcome-checked")}</Pill>
            )}
          </button>
        ))}
      </div>
      <p className="hint">
        {uiText("Or ")}
        <Link to={starterDraftPath(wsId)}>
          {uiText("start from a blank Agent")}
        </Link>
        {uiText(".")}
      </p>
    </div>
  );
}
