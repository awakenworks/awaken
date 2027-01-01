import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Dialog } from "@awaken/ui/core";
import type { ReactNode } from "react";

/** Awaken always-open API adapter over the shared focus-managed dialog. */
export default function Modal({
  title,
  onClose,
  children,
  footer,
  width,
  className,
}: {
  readonly title: ReactNode;
  readonly onClose: () => void | false;
  readonly children: ReactNode;
  readonly footer?: ReactNode;
  readonly width?: string;
  readonly className?: string;
}) {
  useTranslationUpdates();
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) return onClose();
      }}
      title={title}
      closeLabel={uiText("Close")}
      footer={footer}
      className={className}
      style={width ? { width } : undefined}
    >
      {children}
    </Dialog>
  );
}
