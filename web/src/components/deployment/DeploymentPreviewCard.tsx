// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: Inline editable Deployment preview over a committed Assistant tool proposal; explicit operator confirmation invokes POST /v1/deployments.
import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import { ArrowRight } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
import { InlineObjectCard, type InlineObjectCardStatus } from "@awaken/ui/ai";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import type { Deployment } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import type { AssistantDeploymentProposal } from "../../lib/assistant-events";
import { cronScheduleLabel } from "../../lib/schedule-timing";
import { TextAreaField, TextField } from "../ui";
import ApiProblemNotice from "../app/ApiProblemNotice";

export default function DeploymentPreviewCard({
  wsId,
  sid,
  callId,
  proposal,
}: {
  readonly wsId: string;
  readonly sid: string;
  readonly callId: string;
  readonly proposal: AssistantDeploymentProposal;
}) {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const qc = useQueryClient();
  const [name, setName] = useState(proposal.name);
  const [expression, setExpression] = useState(proposal.expression);
  const [timezone, setTimezone] = useState(proposal.timezone);
  const [message, setMessage] = useState(proposal.message);
  const [created, setCreated] = useState<Deployment | null>(null);

  const create = useMutation({
    mutationFn: () =>
      api.post<Deployment>(
        ws("/v1/deployments"),
        {
          name: name.trim() || proposal.name,
          agent: proposal.agent,
          environment_id: proposal.environmentId,
          schedule: {
            type: "cron",
            expression: expression.trim(),
            timezone: timezone.trim(),
          },
          initial_events: [
            { type: "user.message", content: [{ type: "text", text: message.trim() }] },
          ],
        },
        { "Idempotency-Key": `deployment-preview:${callId}` },
      ),
    onSuccess: (receipt) => {
      setCreated(receipt);
      void qc.invalidateQueries({ queryKey: ["deployments", wsId] });
    },
  });

  const openInForm = () => {
    const query = new URLSearchParams({
      create: "1",
      assistant_session: sid,
      deployment_proposal: callId,
    });
    nav(`/w/${encodeURIComponent(wsId)}/deployments?${query}`);
  };

  const openDeployments = () => {
    nav(`/w/${encodeURIComponent(wsId)}/deployments`);
  };

  const cardStatus: InlineObjectCardStatus = created
    ? "committed"
    : create.isPending
      ? "submitting"
      : create.error
        ? "error"
        : "editing";

  const trimmedName = name.trim() || proposal.name;
  const scheduleSummary = cronScheduleLabel(expression, app.locale);
  const inputsLocked = create.isPending || Boolean(created);
  const canSubmit = proposal.admitted
    && !created
    && Boolean(name.trim() && expression.trim() && timezone.trim() && message.trim());
  const scheduleUnchanged = expression.trim() === proposal.expression && timezone.trim() === proposal.timezone;

  return (
    <InlineObjectCard
      className="assistant-draft-card deployment-preview-card"
      status={cardStatus}
      sourceLabel={uiText("Deployment")}
      title={trimmedName}
      subtitle={`${proposal.agent} · ${proposal.environmentId} · ${scheduleSummary}`}
      statusLabel={
        created
          ? uiText("Created")
          : create.isPending
            ? uiText("Creating…")
            : create.error
              ? uiText("Failed")
              : proposal.admitted
                ? uiText("Preview")
                : uiText("Needs review")
      }
      receiptSummary={
        created
          ? `${proposal.agent} · ${scheduleSummary} (${timezone.trim() || proposal.timezone})`
          : undefined
      }
      onOpen={created ? openDeployments : undefined}
      error={create.error instanceof Error ? <ApiProblemNotice error={create.error} /> : undefined}
      onSubmit={proposal.admitted && !created ? () => create.mutate() : undefined}
      onRetry={proposal.admitted && !created ? () => create.mutate() : undefined}
      submitDisabled={!canSubmit || create.isPending}
      actions={
        !created ? (
          <Button variant="ghost" size="sm" onClick={openInForm}>
            {uiText("Open in form")} <ArrowRight />
          </Button>
        ) : undefined
      }
      labels={{
        submit: uiText("Confirm and create"),
        submitting: uiText("Creating…"),
        retry: uiText("Retry"),
        open: uiText("Open Deployments"),
        details: uiText("Details"),
        collapse: uiText("Collapse"),
        statusCommitted: uiText("Created"),
      }}
    >
      <div className="deployment-preview-card__fields">
        <TextField
          label={uiText("Name")}
          value={name}
          disabled={inputsLocked}
          onChange={(event) => setName(event.target.value)}
        />
        <div className="deployment-preview-card__schedule-row">
          <TextField
            label={uiText("Cron expression")}
            value={expression}
            disabled={inputsLocked}
            onChange={(event) => setExpression(event.target.value)}
          />
          <TextField
            label={uiText("Timezone")}
            value={timezone}
            disabled={inputsLocked}
            onChange={(event) => setTimezone(event.target.value)}
          />
        </div>
        <span className="mut" style={{ fontSize: 12 }}>
          {scheduleSummary} · <code>{expression.trim() || proposal.expression}</code> · {timezone.trim() || proposal.timezone}
        </span>
        <TextAreaField
          label={uiText("Kickoff message")}
          rows={2}
          value={message}
          disabled={inputsLocked}
          onChange={(event) => setMessage(event.target.value)}
        />
      </div>
      {proposal.nextRuns.length > 0 && scheduleUnchanged ? (
        <div className="deployment-preview-card__runs">
          <span className="mut" style={{ fontSize: 11 }}>{uiText("Upcoming runs")}</span>
          <ul>
            {proposal.nextRuns.map((run) => (
              <li key={run.utcMs}><code>{run.local}</code></li>
            ))}
          </ul>
        </div>
      ) : null}
      {proposal.warnings.includes("agent_not_published") ? (
        <InlineNotice tone="warning">
          {uiText("Agent “{value0}” is not published yet. Publish it or select a published Agent before creating this Deployment.", { values: { value0: proposal.agent } })}
        </InlineNotice>
      ) : null}
    </InlineObjectCard>
  );
}
