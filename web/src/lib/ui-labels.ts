// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Maps product translations into shared @awaken/ui default labels; presentation only.
import { createUiLabels, type UiLabels } from "@awaken/ui/core";
import { enUSUiLabels } from "@awaken/ui/i18n/en-US";
import { zhCNUiLabels } from "@awaken/ui/i18n/zh-CN";
import { text as uiText, type AgentsLocale } from "../i18n";

/** Localized default labels supplied to @awaken/ui primitives via AwakenUiProvider. */
export function buildUiLabels(locale?: AgentsLocale): UiLabels {
  const preset = locale === "zh" ? zhCNUiLabels : enUSUiLabels;
  return createUiLabels({
    ...preset,
    close: uiText("Close"),
    cancel: uiText("Cancel"),
    confirm: uiText("Confirm"),
    submit: uiText("Submit"),
    search: uiText("Search"),
    clearSearch: uiText("Clear search"),
    clear: uiText("Clear"),
    copy: uiText("Copy"),
    copied: uiText("Copied"),
    loading: uiText("Loading…"),
    noMatches: uiText("No matching options"),
    // Omit `details` so JsonInspector preserves its canonical "JSON" summary button contract.
    details: undefined,
    aiAssist: {
      ...preset.aiAssist,
      // `@awaken/ui` AiPatchPreview appends ` selected (${count})` for multi-field patches,
      // so the English base verb must stay "Apply" rather than "Apply selected" (avoiding "Apply selected selected (2)").
      apply: locale === "zh" ? preset.aiAssist?.apply : uiText("Apply"),
    },
    glassBoxPipeline: {
      ...preset.glassBoxPipeline,
      // Keep `formatSummary` unset so callers supplying `labels.badgePrefix` (e.g. "Assistant") are honored.
      formatSummary: undefined,
    },
    collapse: uiText("Collapse"),
    expand: uiText("Expand"),
    retry: uiText("Retry"),
    previous: uiText("Previous"),
    next: uiText("Next"),
    reset: uiText("Reset"),
    selectPlaceholder: uiText("Select an option…"),
    toast: {
      regionLabel: uiText("Notifications"),
      dismiss: uiText("Dismiss notification"),
    },
  });
}
