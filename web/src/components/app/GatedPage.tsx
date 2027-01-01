// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Page gating is a presentation projection and never counts as an authorization proof.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Button, Card } from "@awaken/ui/core";
// Route-level gated page: probes the endpoint via useGate. Absent → the gate
// banner; live → a raw JSON view of the payload (a real, if minimal, surface)
// until a dedicated UI is built. Both the probe and the banner are shared with
// every other gated surface via useGate/<Gate>.

import { useGate } from "../../lib/useGate";
import { useNavigate, useParams } from "react-router";

import Gate from "./Gate";
import { JsonInspector } from "../ui";

export default function GatedPage({
  endpoint,
  probe,
  note,
  fallback,
  fallbackLabel,
}: {
  /** Endpoint used to probe capability availability. */
  endpoint: string;
  /** The single callable path to probe (defaults to the first token of `endpoint`). */
  probe?: string;
  note?: string;
  fallback?: string;
  fallbackLabel?: string;
}) {
  useTranslationUpdates();
  const navigate = useNavigate();
  const { ws: workspace = "default" } = useParams();
  const path = probe ?? endpoint.split(/[ ·]/)[0];
  const state = useGate<unknown>(path);

  return (
    <Card>
      <Gate
        state={state}
        endpoint={endpoint}
        note={note}
        retry={state.refetch}
        action={fallback && fallbackLabel ? (
          <Button variant="primary" onClick={() => navigate(`/w/${workspace}/${fallback}`)}>
            {uiText(fallbackLabel)}
          </Button>
        ) : undefined}
      >
        {(data) => (
          <>
            <p className="hint" role="status">
              {uiText("This capability is enabled, but this Console version does not provide a guided workflow for it. Use the API documentation for now.")}
            </p>
            <JsonInspector value={data} collapsed />
          </>
        )}
      </Gate>
    </Card>
  );
}
