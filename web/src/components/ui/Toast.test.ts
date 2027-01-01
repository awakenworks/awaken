import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import type { ToastRequest } from "@awaken/ui/core";
import { beforeEach, expect, test, vi } from "vitest";
import { ApiClientError } from "../../lib/api/client";
import { ToastProvider, useToast } from "./Toast";

const fixture = vi.hoisted(() => ({ requests: [] as ToastRequest[], dismissed: [] as number[] }));
vi.mock("@awaken/ui/core", async importOriginal => {
  const actual = await importOriginal<typeof import("@awaken/ui/core")>();
  return { ...actual, useToast: () => ({
    push: (request: ToastRequest) => { fixture.requests.push(request); return fixture.requests.length; },
    dismiss: (id: number) => { fixture.dismissed.push(id); },
  }) };
});
beforeEach(() => { fixture.requests.length = 0; fixture.dismissed.length = 0; });

test("typed protocol errors retain one persistent diagnostic projection without nested announcements", () => {
  // T1 Error object -> the canonical API view, unchanged code/detail/id, no
  // flattening. T2 shared Toast owns alert/lifetime -> local announcement off,
  // duration zero, one visual frame. This adapter test verifies configuration;
  // real browser rows own duration, keyboard, locale and dismissal effects.
  const error = new ApiClientError(403, "permission_denied", "diagnostic sentinel", "request-1");
  function Probe() { useToast().err(error); return null; }
  renderToStaticMarkup(createElement(ToastProvider, { children: createElement(Probe) }));
  expect(fixture.requests).toHaveLength(1);
  expect(fixture.requests[0]).toMatchObject({ tone: "error", duration: 0 });
  const html = renderToStaticMarkup(createElement("div", null, fixture.requests[0].message));
  expect(html).toContain("This Workspace does not authorize the requested action.");
  expect(html).toContain("diagnostic sentinel");
  expect(html).toContain("permission_denied");
  expect(html).toContain("request-1");
  expect(html).not.toContain('role="alert"');
  expect(html).toContain("background:transparent");
  expect(error.message).toBe("diagnostic sentinel");
});

test("new protocol feedback replaces the shared error handle without accumulating persistent overlays", () => {
  // T4 first typed error -> shared handle 1; next error -> dismiss only 1;
  // success feedback -> dismiss only 2. The shared owner retains both message
  // rendering and timers; this bridge holds no copied notification collection.
  function Probe() {
    const toast = useToast();
    toast.err(new ApiClientError(503, "first", "first diagnostic"));
    toast.err(new ApiClientError(403, "second", "second diagnostic"));
    toast.ok("Success feedback");
    return null;
  }
  renderToStaticMarkup(createElement(ToastProvider, { children: createElement(Probe) }));
  expect(fixture.requests).toHaveLength(3);
  expect(fixture.dismissed).toEqual([1, 2]);
  expect(fixture.requests[2]).toMatchObject({ tone: "success", message: "Success feedback", duration: 3200 });
});

test.each(["ok", "info", "err"] as const)("authored %s strings keep their original notification semantics with dedupeKey", tone => {
  // T3 already-localized authored string -> exact existing message/tone,
  // finite lifetime, and stable dedupeKey for in-place coalescing.
  function Probe() { useToast()[tone]("Authored message"); return null; }
  renderToStaticMarkup(createElement(ToastProvider, { children: createElement(Probe) }));
  expect(fixture.requests).toEqual([{
    message: "Authored message", tone: tone === "ok" ? "success" : tone === "err" ? "error" : "info",
    duration: tone === "err" ? 6000 : 3200,
    dedupeKey: `${tone}:Authored message`,
  }]);
});
