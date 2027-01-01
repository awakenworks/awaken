// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure Escape-key overlay priority predicate for browser presentation state.

/**
 * Explicit Escape dismissal priority stack (highest to lowest):
 * 1. AlertDialog / Confirm modal (`[role="alertdialog"]`)
 * 2. Modal Dialog / CommandPalette / open Drawer (`[role="dialog"][aria-modal="true"]`, open `.ui-drawer`, `.ui-command-palette`)
 * 3. Docked Console Assistant (`.assistant-fab-panel`)
 *
 * Returns true when a higher-priority overlay is currently active in the DOM,
 * so lower-priority persistent panels (like the docked Copilot) never close
 * prematurely when the user presses Escape inside a dialog, drawer, or palette.
 */
export function hasHigherPriorityOverlay(
  root: Pick<ParentNode, "querySelector"> | null | undefined,
): boolean {
  if (!root) return false;
  return Boolean(
    root.querySelector(
      [
        '[role="alertdialog"]',
        '[role="dialog"][aria-modal="true"]',
        '.ui-command-palette[data-open]:not([data-open="false"])',
        '.ui-drawer[data-open]:not([data-open="false"]):not(.assistant-fab-panel):not([data-presentation="inline"])',
        '.ui-modal[data-open]:not([data-open="false"])',
        '[role="dialog"][data-open]:not([data-open="false"]):not(.assistant-fab-panel)',
      ].join(", "),
    ),
  );
}
