// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Toast state reports workflow effects and has no authority semantics.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ToastProvider as SharedToastProvider, useToast as useSharedToast } from "@awaken/ui/core";
import { createContext, useContext, useMemo, useRef, type ReactNode } from "react";
import ApiProblemNotice from "../app/ApiProblemNotice";

export type ToastTone = "ok" | "err" | "info";
export type ToastApi = {
  readonly push: (tone: ToastTone, text: string) => void;
  readonly ok: (text: string) => void;
  readonly err: (error: unknown) => void;
  readonly info: (text: string) => void;
};

const Context = createContext<ToastApi | null>(null);

export function useToast(): ToastApi {
  const api = useContext(Context);
  if (!api) throw new Error("useToast must be used within <ToastProvider>");
  return api;
}

export function ToastBridge({ children }: { readonly children: ReactNode }) {
  useTranslationUpdates();
  const shared = useSharedToast();
  // An opaque shared-Toast handle, not a parallel notification list/timer.
  const latestError = useRef<number | undefined>(undefined);
  const api = useMemo<ToastApi>(() => {
    const push = (tone: ToastTone, value: string | Error) => {
      if ((value instanceof Error || tone === "ok") && latestError.current !== undefined) {
        shared.dismiss(latestError.current);
        latestError.current = undefined;
      }
      const id = shared.push({
        message: value instanceof Error
          ? <ApiProblemNotice error={value} announce={false} style={{ border: 0, padding: 0, background: "transparent" }} />
          : value,
        tone: tone === "ok" ? "success" : tone === "err" ? "error" : "info",
        // One latest protocol failure remains operable until dismissal or
        // subsequent error/success feedback; retries cannot pile up overlays.
        // Authored string notifications coalesce repeated messages via dedupeKey.
        duration: value instanceof Error ? 0 : tone === "err" ? 6_000 : 3_200,
        ...(typeof value === "string" ? { dedupeKey: `${tone}:${value}` } : {}),
      });
      if (value instanceof Error) latestError.current = id;
    };
    return {
      push,
      ok: (text) => push("ok", text),
      err: (error) => push("err", error instanceof Error ? error : String(error)),
      info: (text) => push("info", text),
    };
  }, [shared]);
  return <Context.Provider value={api}>{children}</Context.Provider>;
}

export function ToastProvider({ children }: { readonly children: ReactNode }) {
  useTranslationUpdates();
  return (
    <SharedToastProvider
      dismissLabel={uiText("Dismiss notification")}
      maxVisible={5}
      placement="bottom-end"
      regionLabel={uiText("Notifications")}
    >
      <ToastBridge>{children}</ToastBridge>
    </SharedToastProvider>
  );
}
