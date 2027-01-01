import { createElement, type ComponentType, type ComponentProps } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import Modal from "./Modal";
import Drawer from "./Drawer";

let change: (open: boolean) => unknown;
vi.mock("@awaken/ui/core", () => ({
  Dialog: (props: { onOpenChange: typeof change }) => {
    change = props.onOpenChange;
    return createElement("div", null, "shared-dialog");
  },
  Drawer: (props: { onOpenChange: typeof change }) => {
    change = props.onOpenChange;
    return createElement("div", null, "shared-drawer");
  },
}));

it("forwards a refused close to the existing shared dismissal owner", () => {
  // Causes: explicit close/open; owner refuses/accepts.
  // D1 close + refusal -> false reaches shared headless cancellation, preserving
  // focus and the pending request. D2 close + acceptance -> one callback;
  // D3 open request -> no close callback. Shared UI owns actual focus behavior;
  // this adapter must not discard its cancellation signal.
  const surfaces: ComponentType<ComponentProps<typeof Drawer>>[] = [Modal, Drawer];
  for (const Surface of surfaces) for (const refused of [false, true]) {
    const close = vi.fn(() => refused ? false as const : undefined);
    renderToStaticMarkup(createElement(Surface, { title: "Access", onClose: close, children: "Form" }));
    expect(change(true)).toBeUndefined();
    expect(close).not.toHaveBeenCalled();
    expect(change(false)).toBe(refused ? false : undefined);
    expect(close).toHaveBeenCalledTimes(1);
  }
});
