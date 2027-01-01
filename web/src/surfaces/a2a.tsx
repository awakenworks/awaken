// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: The A2A surface renders and mutates protocol-facing configuration; peers and transport
// @formal reason: stay external.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Button, Card } from "@awaken/ui/core";
import { useMutation } from "@tanstack/react-query";
import { api } from "../lib/api/client";

export default function A2aSurface() {
  useTranslationUpdates();
  const card = useMutation({
    mutationFn: () => api.get<Record<string, unknown>>("/.well-known/agent-card.json"),
  });
  return (
    <>
      <Card>
        <h2>{uiText("Published Agent Card")}</h2>
        <p className="hint">
          {uiText("Inspect the exact public contract that other A2A clients discover for this Awaken deployment. Configure outbound peers in an Agent's Collaboration settings.")}
        </p>
        <Button variant="primary" disabled={card.isPending} onClick={() => card.mutate()}>
          {(card.isPending ? uiText("Loading…") : uiText("Inspect published card"))}
        </Button>
        {card.data && (
          <pre className="mono" style={{ whiteSpace: "pre-wrap", fontSize: 11.5, marginTop: 10 }}>
            {JSON.stringify(card.data, null, 2)}
          </pre>
        )}
        {card.error instanceof Error && <ApiProblemNotice error={card.error} />}
      </Card>
      <Card>
        <h2>{uiText("This Awaken deployment is an A2A Agent")}</h2>
        <p className="hint">
          {uiText("Other A2A clients can discover this server from the public card, then send or stream messages. Task status, cancellation, subscriptions, and notifications remain attached to the same Session.")}
        </p>
        <ul className="protocol-endpoints">
          <li><code>GET /.well-known/agent-card.json</code></li>
          <li><code>POST /v1/a2a/message:send</code></li>
          <li><code>POST /v1/a2a/message:stream</code></li>
          <li><code>POST /v1/a2a</code></li>
        </ul>
      </Card>
    </>
  );
}
