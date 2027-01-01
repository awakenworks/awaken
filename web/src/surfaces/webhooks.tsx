// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Webhook subscription CRUD, one-time secret display, and delivery-health rendering are
// @formal reason: console workflows; the browser neither emits nor proves committed delivery.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { ExternalLink, KeyRound, X } from "@awaken/ui/icons";
import { Button, Card, CopyButton, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useApp } from "../lib/app-state";
import { api, ws } from "../lib/api/client";
import { EmptyState, Pill, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import { PageNextStep } from "../components/app/PageIntentHeader";

export interface WebhookSubscription {
  id: string;
  workspace_id: string;
  url: string;
  event_types: string[];
  disabled: boolean;
  consecutive_failures: number;
}

interface WebhookList {
  data: WebhookSubscription[];
  has_more: boolean;
}

interface CreatedWebhook extends WebhookSubscription {
  secret: string;
}

export type WebhookHealth = "active" | "degraded" | "paused" | "delivery_failed";

/** Delivery state is operational evidence, not a synonym for the authored
 * enabled switch. Keep a manually paused endpoint distinct from one disabled
 * after repeated delivery failures. */
export function webhookHealth(subscription: Pick<WebhookSubscription, "disabled" | "consecutive_failures">): WebhookHealth {
  if (subscription.disabled) return subscription.consecutive_failures > 0 ? "delivery_failed" : "paused";
  return subscription.consecutive_failures > 0 ? "degraded" : "active";
}

export function parseEventTypes(value: string): string[] {
  return [...new Set(value.split(/[\n,]/).map((item) => item.trim()).filter(Boolean))];
}

function newWebhookId(): string {
  return `wh_${globalThis.crypto.randomUUID().replaceAll("-", "")}`;
}

function healthLabel(health: WebhookHealth): string {
  switch (health) {
    case "active": return uiText("Active");
    case "degraded": return uiText("Delivery retrying");
    case "paused": return uiText("Paused");
    case "delivery_failed": return uiText("Disabled after failures");
  }
}

export default function WebhooksSurface() {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const toast = useToast();
  const confirm = useConfirm();
  const queryKey = ["webhook-subscriptions", app.workspaceId];
  const subscriptions = useQuery({
    queryKey,
    queryFn: () => api.get<WebhookList>(ws("/v1/config/webhook-subscriptions")),
    retry: false,
  });
  const [url, setUrl] = useState("");
  const [events, setEvents] = useState("");
  const [created, setCreated] = useState<CreatedWebhook | null>(null);

  const create = useMutation({
    mutationFn: () => api.put<CreatedWebhook>(ws(`/v1/config/webhook-subscriptions/${newWebhookId()}`), {
      url: url.trim(),
      event_types: parseEventTypes(events),
    }),
    onSuccess: (result) => {
      setCreated(result);
      setUrl("");
      setEvents("");
      void qc.invalidateQueries({ queryKey });
      toast.ok(uiText("Webhook endpoint created."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const update = useMutation({
    mutationFn: ({ subscription, disabled }: { subscription: WebhookSubscription; disabled: boolean }) =>
      api.put<WebhookSubscription>(ws(`/v1/config/webhook-subscriptions/${encodeURIComponent(subscription.id)}`), {
        url: subscription.url,
        event_types: subscription.event_types,
        disabled,
      }),
    onSuccess: (_, variables) => {
      void qc.invalidateQueries({ queryKey });
      toast.ok(variables.disabled
        ? uiText("Webhook paused.")
        : uiText("Webhook enabled. New events will be delivered."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const remove = useMutation({
    mutationFn: (id: string) => api.del(ws(`/v1/config/webhook-subscriptions/${encodeURIComponent(id)}`)),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey });
      toast.ok(uiText("Webhook deleted."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });

  const deleteWebhook = async (subscription: WebhookSubscription) => {
    const approved = await confirm({
      title: uiText("Delete this webhook?"),
      body: uiText("Future events will stop immediately and the signing secret cannot be recovered. This cannot be undone."),
      confirmLabel: uiText("Delete webhook"),
      danger: true,
    });
    if (approved) remove.mutate(subscription.id);
  };

  return (
    <div className="stack">
      {created && (
        <InlineNotice
          tone="warning"
          className="webhook-secret-banner"
          icon={<KeyRound />}
          actions={
            <>
              <CopyButton value={created.secret} label={uiText("Copy secret")} copiedLabel={uiText("Copied")} />
              <Button variant="ghost" aria-label={uiText("Dismiss")} onClick={() => setCreated(null)}><X /></Button>
            </>
          }
        >
          <span className="webhook-secret-copy">
            <strong>{uiText("Signing secret shown once")}</strong>
            <code>{created.secret}</code>
            <small>{uiText("Store it as ANTHROPIC_WEBHOOK_SIGNING_KEY in your receiver. Awaken cannot show it again.")}</small>
          </span>
        </InlineNotice>
      )}

      <Card>
        <h2>{uiText("Send lifecycle events to your backend")}</h2>
        <p className="hint">
          {uiText("Awaken signs and sends major Agent and Session state changes to a public HTTPS endpoint. Webhooks complement the live Session stream; they are not an inbound protocol for calling an Agent.")}
        </p>
        <ol className="protocol-endpoints">
          <li>{uiText("Create the endpoint and copy its signing secret once.")}</li>
          <li>{uiText("Verify webhook-id, webhook-timestamp, and webhook-signature before parsing the body.")}</li>
          <li>{uiText("Deduplicate by the stable event id, fetch the referenced object, then return any 2xx response.")}</li>
        </ol>
        <a className="protocol-help-link" href="https://platform.claude.com/docs/en/managed-agents/webhooks" target="_blank" rel="noreferrer">
          {uiText("Read the compatible Managed Agents webhook guide")} <ExternalLink />
        </a>
      </Card>

      <Card>
        <h2>{uiText("Create webhook endpoint")}</h2>
        <div className="webhook-create-grid">
          <TextField
            label={uiText("Public HTTPS URL")}
            value={url}
            onChange={(event) => setUrl(event.target.value)}
            placeholder="https://events.example.com/awaken"
            type="url"
            autoComplete="url"
            hint={uiText("Private, loopback, metadata, and non-HTTPS addresses are rejected.")}
          />
          <TextAreaField
            label={uiText("Event types · optional")}
            value={events}
            onChange={(event) => setEvents(event.target.value)}
            rows={3}
            mono
            placeholder={uiText("session.status_idled\nsession.status_terminated")}
            hint={uiText("Leave empty for every lifecycle event emitted by this Awaken deployment. Separate exact webhook event names with commas or new lines; SSE names may differ.")}
          />
        </div>
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button variant="primary" disabled={create.isPending || !url.trim()} onClick={() => create.mutate()}>
            {(create.isPending ? uiText("Creating…") : uiText("Create endpoint"))}
          </Button>
        </div>
      </Card>

      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Endpoint")}</th>
              <th>{uiText("Events")}</th>
              <th>{uiText("Delivery")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {(subscriptions.data?.data ?? []).map((subscription) => {
              const health = webhookHealth(subscription);
              return (
                <tr key={subscription.id}>
                  <td data-label={uiText("Endpoint")}>
                    <strong className="webhook-url">{subscription.url}</strong>
                    <TechnicalId value={subscription.id} />
                  </td>
                  <td data-label={uiText("Events")}>
                    {(subscription.event_types.length === 0 ? <span className="mut">{uiText("All emitted lifecycle events")}</span> : <div className="webhook-event-list">{subscription.event_types.map((event) => <code key={event}>{event}</code>)}</div>)}
                  </td>
                  <td data-label={uiText("Delivery")}>
                    <Pill tone={health === "active" ? "ok" : health === "paused" ? "neutral" : "warn"}>{healthLabel(health)}</Pill>
                    {subscription.consecutive_failures > 0 && (
                      <small className="mut">{uiText("{value0} consecutive failures", { values: { value0: subscription.consecutive_failures } })}</small>
                    )}
                  </td>
                  <td className="responsive-table-actions">
                    <div className="row" style={{ justifyContent: "flex-end" }}>
                      <Button
                        disabled={update.isPending && update.variables?.subscription.id === subscription.id}
                        onClick={() => update.mutate({ subscription, disabled: !subscription.disabled })}
                      >
                        {(subscription.disabled ? uiText("Enable") : uiText("Pause"))}
                      </Button>
                      <Button variant="danger" disabled={remove.isPending && remove.variables === subscription.id} onClick={() => void deleteWebhook(subscription)}>
                        {uiText("Delete")}
                      </Button>
                    </div>
                  </td>
                </tr>
              );
            })}
            {!subscriptions.error && !subscriptions.isLoading && (subscriptions.data?.data.length ?? 0) === 0 && (
              <tr><td colSpan={4}><EmptyState title={uiText("No webhook endpoints")} hint={uiText("Create one when an external backend needs durable lifecycle notifications without polling.")} action={<PageNextStep />}/></td></tr>
            )}
          </tbody>
        </table>
        {subscriptions.isLoading && <p className="mut" style={{ padding: 16 }}>{uiText("Loading webhook endpoints…")}</p>}
        {subscriptions.error instanceof Error && <ApiProblemNotice intent="read" error={subscriptions.error} style={{ margin: 16 }} actions={<Button onClick={() => void subscriptions.refetch()}>{uiText("Try again")}</Button>} />}
      </Card>
    </div>
  );
}
