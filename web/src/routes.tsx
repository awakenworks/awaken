// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The complete browser route table defines reachable console workflows and is not in the
// @formal reason: Rust proof surface.
import { createBrowserRouter, Navigate, useParams } from "react-router";
import AppShell from "./components/app/AppShell";
import GatedPage from "./components/app/GatedPage";
import SurfaceRoute from "./components/app/SurfaceRoute";
import { lazySurface } from "./lib/surface-load";
import RouteErrorPage from "./components/app/RouteErrorPage";
import { navRoutePattern, type NavKey } from "./lib/navigation/paths";

const AccessSurface = lazySurface(() => import("./surfaces/access"));
const ArtifactsSurface = lazySurface(() => import("./surfaces/artifacts"));
const AssistantSurface = lazySurface(() => import("./surfaces/assistant"));
const DeploymentsSurface = lazySurface(() => import("./surfaces/deployments"));
const DreamDetailSurface = lazySurface(() => import("./surfaces/dream-detail"));
const EnvironmentsSurface = lazySurface(() => import("./surfaces/environments"));
const FilesSurface = lazySurface(() => import("./surfaces/files"));
const MemorySurface = lazySurface(() => import("./surfaces/memory"));
const McpOverviewSurface = lazySurface(() => import("./surfaces/mcp-overview"));
const ModelsSurface = lazySurface(() => import("./surfaces/models"));
const PermissionsSurface = lazySurface(() => import("./surfaces/permissions"));
const SkillsSurface = lazySurface(() => import("./surfaces/skills"));
const AgentEditorSurface = lazySurface(() => import("./surfaces/agent-editor"));
const AgentsSurface = lazySurface(() => import("./surfaces/agents"));
const WorkspaceOverviewSurface = lazySurface(() => import("./surfaces/workspace-overview"));
const ProtocolsSurface = lazySurface(() => import("./surfaces/protocols"));
const QuickstartSurface = lazySurface(() => import("./surfaces/quickstart"));
const SessionDetailSurface = lazySurface(() => import("./surfaces/session-detail"));
const SessionsSurface = lazySurface(() => import("./surfaces/sessions"));
const TelemetrySurface = lazySurface(() => import("./surfaces/telemetry"));
const VaultsSurface = lazySurface(() => import("./surfaces/vaults"));
const WebhooksSurface = lazySurface(() => import("./surfaces/webhooks"));
const navRoute = (key: NavKey) => navRoutePattern(key);

/** Merged pages keep their old addresses: each redirects to its new home. */
function WorkspaceRedirect({ to }: { to: string }) {
  const { ws = "default" } = useParams();
  return <Navigate replace to={`/w/${encodeURIComponent(ws)}/${to}`} />;
}

export const router = createBrowserRouter([
  {
    path: "/",
    element: <AppShell />,
    children: [{ errorElement: <RouteErrorPage />, children: [
      { index: true, element: <Navigate to="/w/default/overview" replace /> },

      // A workspace owns BOTH its run resources and its config/supply (ADR-0051):
      // everything is addressed under /w/:ws/… with the active workspace scope.
      { path: navRoute("overview"), element: <WorkspaceOverviewSurface /> },
      { path: navRoute("sessions"), element: <SurfaceRoute surface="managed_runtime"><SessionsSurface /></SurfaceRoute> },
      { path: "w/:ws/sessions/:sid", element: <SurfaceRoute surface="managed_runtime"><SessionDetailSurface /></SurfaceRoute> },
      { path: navRoute("quickstart"), element: <QuickstartSurface /> },
      { path: navRoute("agents"), element: <AgentsSurface /> },
      { path: "w/:ws/agents/:id", element: <AgentEditorSurface /> },
      { path: "w/:ws/assistant", element: <SurfaceRoute surface="managed_runtime"><AssistantSurface /></SurfaceRoute> },
      { path: navRoute("environments"), element: <SurfaceRoute surface="managed_runtime"><EnvironmentsSurface /></SurfaceRoute> },
      { path: navRoute("files"), element: <SurfaceRoute surface="managed_runtime"><FilesSurface /></SurfaceRoute> },
      { path: navRoute("artifacts"), element: <SurfaceRoute surface="managed_runtime"><ArtifactsSurface /></SurfaceRoute> },
      { path: navRoute("mcp"), element: <SurfaceRoute surface="managed_runtime"><McpOverviewSurface /></SurfaceRoute> },
      { path: navRoute("vaults"), element: <SurfaceRoute surface="managed_runtime"><VaultsSurface /></SurfaceRoute> },
      { path: navRoute("permissions"), element: <SurfaceRoute surface="managed_runtime"><PermissionsSurface /></SurfaceRoute> },
      { path: navRoute("telemetry"), element: <SurfaceRoute surface="managed_runtime"><TelemetrySurface /></SurfaceRoute> },
      { path: navRoute("memory"), element: <SurfaceRoute surface="managed_runtime"><MemorySurface /></SurfaceRoute> },
      { path: "w/:ws/memory/dreams/:dreamId", element: <SurfaceRoute surface="managed_runtime"><DreamDetailSurface /></SurfaceRoute> },
      { path: navRoute("deployments"), element: <SurfaceRoute surface="managed_runtime"><DeploymentsSurface /></SurfaceRoute> },
      { path: navRoute("skills"), element: <SurfaceRoute surface="managed_runtime"><SkillsSurface /></SurfaceRoute> },
      { path: navRoute("models"), element: <ModelsSurface /> },
      { path: "w/:ws/credentials", element: <WorkspaceRedirect to="models#models-advanced" /> },
      { path: navRoute("a2a"), element: <WorkspaceRedirect to="protocols#a2a-federation" /> },
      { path: navRoute("protocols"), element: <SurfaceRoute surface="managed_runtime"><ProtocolsSurface /></SurfaceRoute> },
      { path: navRoute("webhooks"), element: <SurfaceRoute surface="managed_runtime"><WebhooksSurface /></SurfaceRoute> },
      { path: navRoute("access"), element: <SurfaceRoute surface="access_management"><AccessSurface /></SurfaceRoute> },
      // Settings folded into the account menu (preferences) and Models & credentials → Advanced.
      { path: "w/:ws/settings", element: <WorkspaceRedirect to="models#models-advanced" /> },

      { path: "w/:ws/dashboard", element: <GatedPage endpoint="/v1/runs/summary" fallback="sessions" fallbackLabel="Open Sessions" /> },
      { path: "w/:ws/audit-log", element: <GatedPage endpoint="/v1/audit-log" fallback="access" fallbackLabel="Open Access" /> },
      { path: "w/:ws/datasets", element: <GatedPage endpoint="/v1/eval/datasets" fallback="agents" fallbackLabel="Open Agents" /> },
      { path: "w/:ws/eval-runs", element: <GatedPage endpoint="/v1/eval/runs" fallback="agents" fallbackLabel="Open Agents" /> },
      { path: "*", element: <RouteErrorPage notFound /> },
    ] }],
  },
]);
