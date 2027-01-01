// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Route failure recovery is a browser projection, not an operation retry or authority.
import { useLocation, useNavigate } from "react-router";
import { workspaceFromPath } from "../../lib/api/client";
import { ErrorState } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { reloadSurfaceByUser } from "../../lib/surface-load";

/** The router keeps the shell and URL; only an explicit reload retries loading. */
export default function RouteErrorPage({ notFound = false }: { notFound?: boolean } = {}) {
  useTranslationUpdates();
  const location = useLocation();
  const navigate = useNavigate();
  const workspace = workspaceFromPath(location.pathname) || "default";
  return <ErrorState
    title={uiText(notFound ? "Page not found" : "This page could not load")}
    body={uiText(notFound ? "Check the page address or return to this Workspace’s overview." : "Check your connection, then reload this page. Your saved work is unchanged.")}
    action={notFound ? { label: uiText("Return to overview"), onClick: () => navigate(`/w/${encodeURIComponent(workspace)}/overview`) } : { label: uiText("Reload page"), onClick: reloadSurfaceByUser }}
  />;
}
