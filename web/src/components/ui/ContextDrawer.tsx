// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Domain content remains in the editor; the shared Drawer owns retention, focus and dismissal.
import { Drawer } from "@awaken/ui/core";
import { useRef, type ReactNode, type RefObject } from "react";
import { text as uiText, useTranslationUpdates } from "../../i18n";

/** The product keeps its original editor DOM scope and placement. The one
 * shared Drawer owns the retained child tree, non-modal focus and Escape. */
export default function ContextDrawer({ open, title, description, onClose, children, footer, wide, restoreFocusTo }: {
  open: boolean;
  title: string;
  description?: string;
  onClose: () => void;
  children: ReactNode;
  footer?: ReactNode;
  wide?: boolean;
  restoreFocusTo?: RefObject<HTMLElement | null>;
}) {
  useTranslationUpdates();
  const portalContainer = useRef<HTMLDivElement>(null);
  return <>
    <div ref={portalContainer} style={{ display: "contents" }} />
    <Drawer open={open} modal={false} keepMounted closeOnOutsidePress={false}
      portalContainer={portalContainer} restoreFocusTo={restoreFocusTo} title={title} description={description} footer={footer}
      closeLabel={uiText("Close")} size={wide ? "lg" : "md"} data-wide={wide || undefined}
      className="context-drawer" classes={{ viewport: "context-drawer__viewport", header: "context-drawer__header", body: "context-drawer__body", footer: "context-drawer__footer" }}
      onOpenChange={(next) => { if (!next) onClose(); }}>
      {children}
    </Drawer>
  </>;
}
