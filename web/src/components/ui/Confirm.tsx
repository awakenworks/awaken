import { text as uiText } from "../../i18n";
import { useConfirm as useSharedConfirm } from "@awaken/ui/core";
import { useCallback } from "react";
import { useApp } from "../../lib/app-state";

export interface ConfirmOpts {
  readonly title: string;
  readonly body?: string;
  readonly confirmLabel?: string;
  readonly cancelLabel?: string;
  readonly danger?: boolean;
}

export type ConfirmFn = (options: ConfirmOpts) => Promise<boolean>;

/** Adds Awaken's bilingual defaults to the shared serialized confirm queue. */
export function useConfirm(): ConfirmFn {
  const confirm = useSharedConfirm();
  const app = useApp();
  return useCallback((options: ConfirmOpts) => confirm({
    title: options.title,
    description: options.body,
    confirmLabel: options.confirmLabel ?? uiText("Confirm"),
    cancelLabel: options.cancelLabel ?? uiText("Cancel"),
    danger: options.danger,
  }), [app, confirm]);
}
