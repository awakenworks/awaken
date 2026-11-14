// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The header projects route intent into presentation state; no formal claim is made.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { useLocation } from "react-router";
import { pageIntentForPath } from "../../lib/page-intents";
import { visibleNavigation } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";

export function PageHelp() {
  useTranslationUpdates();
  const location = useLocation();
  const intent = pageIntentForPath(location.pathname);
  if (!intent) return null;
  return <details className="page-help">
    <summary>{uiText("Page help")}</summary>
    <p>{intent.description}</p>
    <aside><small>{uiText("Recommended next step")}</small><strong>{intent.outcome}</strong></aside>
  </details>;
}

/** The page's purpose and recommended next step, shown only where a page has
 * nothing to work on yet. Populated pages keep just their heading. */
export function PageNextStep() {
  useTranslationUpdates();
  const location = useLocation();
  const intent = pageIntentForPath(location.pathname);
  if (!intent) return null;
  return <aside className="page-next-step">
    <p>{intent.description}</p>
    <small>{uiText("Recommended next step")}</small>
    <strong>{intent.outcome}</strong>
  </aside>;
}

/** Model supply is "Models & credentials" with BYOK and "Models" when hosted;
 * the heading follows the same navigation label. */
function ModelsHeading({ fallback }: { fallback: string }) {
  const capabilities = useConfigCapabilities();
  return <>{visibleNavigation(capabilities.data).find((item) => item.key === "models")?.label ?? fallback}</>;
}

export default function PageIntentHeader() {
  useTranslationUpdates();
  const location = useLocation();
  const intent = pageIntentForPath(location.pathname);
  // Entity workbenches own their task heading and reuse the same help content.
  if (!intent || /^\/w\/[^/]+\/(?:sessions|agents)\/[^/]+$/.test(location.pathname)) return null;
  return (
    <header className="page-purpose">
      <h1>{/^\/w\/[^/]+\/models$/.test(location.pathname) ? <ModelsHeading fallback={intent.title} /> : intent.title}</h1>
    </header>
  );
}
