import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Drawer as SharedDrawer } from "@awaken/ui/core";
import type { ReactNode } from "react";

/** Awaken always-open API adapter over the shared focus-managed drawer. */
export default function Drawer({
  title,
  onClose,
  children,
}: {
  readonly title: string;
  readonly onClose: () => void | false;
  readonly children: ReactNode;
}) {
  useTranslationUpdates();
  return (
    <SharedDrawer
      open
      onOpenChange={(open) => {
        if (!open) return onClose();
      }}
      title={title}
      closeLabel={uiText("Close")}
    >
      {children}
    </SharedDrawer>
  );
}
