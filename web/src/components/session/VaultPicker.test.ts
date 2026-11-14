import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test, vi } from "vitest";
import VaultPicker from "./VaultPicker";

const fixture = vi.hoisted(() => ({ archived: false, query: vi.fn() }));
vi.mock("@tanstack/react-query", async importOriginal => ({
  ...await importOriginal<typeof import("@tanstack/react-query")>(),
  useQuery: (options: unknown) => {
    fixture.query(options);
    return { data: { data: [{ id: "vlt_1", display_name: "Human Vault", archived_at: fixture.archived ? "archived" : null }] }, error: null, isPending: false };
  },
}));
vi.mock("../../lib/app-state", () => ({ useApp: () => ({ workspaceId: "authorized-workspace" }) }));

test.each([true, false])("active Vault selected=%s retains per-control Session scope and exact identity", selected => {
  // V1 active + selected/unselected -> one real shared native checkbox, exact
  // id/name/checked projection. V2 focus may jump into the group -> EACH native
  // name includes Session-only scope, rather than relying on ancestor speech.
  // V3 render -> no selection, API write, grant or caller callback fabricated.
  fixture.archived = false;
  fixture.query.mockClear();
  const values = selected ? ["vlt_1"] : [];
  const onChange = vi.fn();
  const html = renderToStaticMarkup(createElement(VaultPicker, { selected: values, onChange }));
  const label = html.match(/<label\b[^>]*>[\s\S]*?<\/label>/)?.[0];
  expect(label).toBeDefined();
  expect(label).toContain('type="checkbox"');
  expect(label).toContain("Human Vault");
  expect(label).toContain("vlt_1");
  expect(label).toContain("Runtime Secret Vaults for this Session");
  expect(label!.includes('checked=""')).toBe(selected);
  expect(fixture.query).toHaveBeenCalledWith(expect.objectContaining({ queryKey: ["vaults", "authorized-workspace"] }));
  expect(values).toEqual(selected ? ["vlt_1"] : []);
  expect(onChange).not.toHaveBeenCalled();
});

test("archived Vaults remain unavailable without inventing a different selection", () => {
  // V4 archived + a previous selected coordinate -> no new control/selection;
  // the same existing value reaches the caller unchanged and remains its owner.
  fixture.archived = true;
  const values = ["vlt_1"];
  const onChange = vi.fn();
  const html = renderToStaticMarkup(createElement(VaultPicker, { selected: values, onChange }));
  expect(html).not.toContain('type="checkbox"');
  expect(values).toEqual(["vlt_1"]);
  expect(onChange).not.toHaveBeenCalled();
});
