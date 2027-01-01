// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Browser-only dirty-form navigation blocker over react-router; owns no durable state or server authority.
// Block navigation away from a dirty form: an in-app router block (confirm modal
// via the browser's blocker prompt) plus a beforeunload guard for tab close/reload.

import { useEffect } from "react";
import { useUnsavedChangesGuard } from "@awaken/ui/core";
import { useBlocker } from "react-router";

/** Guard the current route while `dirty` is true. `message` is shown when the
 * user tries to leave; returning here lets them stay. */
export function useUnsavedGuard(
  dirty: boolean,
  message: string,
  allowNavigation?: (nextPathname: string) => boolean,
): void {
  const guard = useUnsavedChangesGuard(dirty, message);
  // In-app navigation: block the transition and ask before leaving unless the
  // caller explicitly permits an internal route handoff (e.g. /agents/new -> /agents/:id).
  const blocker = useBlocker(({ nextLocation }) => dirty && !allowNavigation?.(nextLocation.pathname));
  useEffect(() => {
    if (blocker.state === "blocked") {
      if (!guard(blocker.proceed)) blocker.reset();
    }
  }, [blocker, guard]);
}
