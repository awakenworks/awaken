// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Surface routing selects the visible workspace page; React routing remains outside Rust
// @formal reason: proofs.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Button, Card, Skeleton } from "@awaken/ui/core";

import type { ReactNode } from "react";
import { useNavigate, useParams } from "react-router";
import type { ConfigCapabilitiesView } from "../../lib/api/types";
import { hasSurface } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import ApiProblemNotice from "./ApiProblemNotice";

export default function SurfaceRoute({
  surface,
  children,
}: {
  surface: keyof ConfigCapabilitiesView["surfaces"];
  children: ReactNode;
}) {
  useTranslationUpdates();
  const capabilities = useConfigCapabilities();
  const navigate = useNavigate();
  const { ws = "default" } = useParams();

  if (capabilities.isPending) return <Skeleton height={80} />;
  if (capabilities.isError) {
    return (
      <Card>
        <ApiProblemNotice intent="read" error={capabilities.error} actions={<Button onClick={() => void capabilities.refetch()}>{uiText("Try again")}</Button>} />
      </Card>
    );
  }
  if (!hasSurface(capabilities.data, surface)) {
    return (
      <Card className="capability-unavailable">
        <span className="readiness-icon attention" aria-hidden="true">!</span>
        <div>
          <h2>{uiText("Not available in this deployment")}</h2>
          <p className="mut">{uiText("This URL is valid, but the running Awaken role does not expose this capability. No data was changed.")}</p>
          <span className="row">
            <Button variant="primary" onClick={() => navigate(`/w/${encodeURIComponent(ws)}/overview`)}>{uiText("Return to overview")}</Button>
            <Button onClick={() => navigate(`/w/${encodeURIComponent(ws)}/models`)}>{uiText("Review available configuration")}</Button>
          </span>
        </div>
      </Card>
    );
  }
  return <>{children}</>;
}
