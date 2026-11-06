import { describe, expect, it, vi } from "vitest";
import { loadSurface } from "./surface-load";
import { createSurfaceReload } from "./surface-reload";

const RELOAD_WINDOW_MS = 30_000;
const SURFACE_RELOAD_KEY = "awaken.console.surfaceReloadAt";

function memoryPolicy(options: { storage?: boolean; throwing?: boolean; now?: number } = {}) {
  const values = new Map<string, string>();
  const state = { reloads: 0, now: options.now ?? 1_000_000 };
  const storage = {
    getItem: (key: string) => {
      if (options.throwing) throw new Error("storage denied");
      return values.get(key) ?? null;
    },
    setItem: (key: string, value: string) => {
      if (options.throwing) throw new Error("storage denied");
      values.set(key, value);
    },
    removeItem: (key: string) => {
      if (options.throwing) throw new Error("storage denied");
      values.delete(key);
    },
  };
  const newDocument = () => createSurfaceReload({
    storage: () => (options.storage === false ? undefined : storage),
    reload: () => {
      state.reloads += 1;
    },
    now: () => state.now,
  });
  return { policy: newDocument(), newDocument, state, storage, values };
}

const failed = () => Promise.reject(new TypeError("Failed to fetch dynamically imported module"));
const pendingFor = async (promise: Promise<unknown>) =>
  Promise.race([promise.then(() => "settled", () => "rejected"), new Promise((r) => setTimeout(() => r("pending"), 20))]);

describe("surface load recovery", () => {
  it("R1 reloads once for a failed load and stays pending while the page reloads", async () => {
    const { policy, state, values } = memoryPolicy();
    expect(await pendingFor(loadSurface(failed, policy))).toBe("pending");
    expect(state.reloads).toBe(1);
    expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${state.now}:1`);
  });

  it("records each retry immediately and delays the first and second reloads", () => {
    // R1+R5: a delayed retry owns the existing tab guard during the wait.
    // Another module's success in the same document cannot retire that guard.
    // A fresh document may reserve the second attempt, then R2 refuses a third.
    const { storage, values } = memoryPolicy();
    const reload = vi.fn();
    vi.stubGlobal("sessionStorage", storage);
    vi.stubGlobal("location", { reload });
    vi.useFakeTimers();
    try {
      const policy = createSurfaceReload();
      expect(policy.tryReload()).toBe(true);
      const started = Date.now();
      expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${started}:1`);
      policy.settle();
      expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${started}:1`);
      expect(policy.tryReload()).toBe(false);
      policy.reloadByUser();
      expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${started}:1`);
      vi.advanceTimersByTime(999);
      expect(reload).not.toHaveBeenCalled();
      vi.advanceTimersByTime(1);
      expect(reload).toHaveBeenCalledTimes(1);
      expect(createSurfaceReload().tryReload()).toBe(true);
      expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${started}:2`);
      vi.advanceTimersByTime(1_999);
      expect(reload).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(1);
      expect(reload).toHaveBeenCalledTimes(2);
      expect(createSurfaceReload().tryReload()).toBe(false);
    } finally {
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("R2 surfaces a failure after both attempts inside the same window", async () => {
    const { policy, newDocument, state } = memoryPolicy();
    void loadSurface(failed, policy);
    await Promise.resolve();
    void loadSurface(failed, newDocument());
    await Promise.resolve();
    state.now += RELOAD_WINDOW_MS - 1;
    await expect(loadSurface(failed, newDocument())).rejects.toThrow("Failed to fetch dynamically imported module");
    expect(state.reloads).toBe(2);
  });

  it("R6 an explicit reload after exhaustion starts a fresh bounded window", () => {
    // Two automatic attempts are exhausted. One user action clears only this
    // document's previous attempt record. Duplicate actions do not reload
    // twice, and the next document has the original automatic allowance.
    const { policy, newDocument, state, values } = memoryPolicy();
    expect(policy.tryReload()).toBe(true);
    expect(newDocument().tryReload()).toBe(true);
    const exhausted = newDocument();
    expect(exhausted.tryReload()).toBe(false);
    exhausted.reloadByUser();
    exhausted.reloadByUser();
    expect(state.reloads).toBe(3);
    expect(values.has(SURFACE_RELOAD_KEY)).toBe(false);
    expect(newDocument().tryReload()).toBe(true);
    expect(newDocument().tryReload()).toBe(true);
    expect(newDocument().tryReload()).toBe(false);
    expect(state.reloads).toBe(5);
  });

  it("counts an older timestamp-only guard as one attempt", () => {
    // R1+R2: an existing tab has already reloaded once under the old format.
    const { policy, newDocument, state, values } = memoryPolicy();
    values.set(SURFACE_RELOAD_KEY, String(state.now));
    expect(policy.tryReload()).toBe(true);
    expect(values.get(SURFACE_RELOAD_KEY)).toBe(`${state.now}:2`);
    expect(newDocument().tryReload()).toBe(false);
  });

  it("R2 boundary: a failure after the window is a new transient and reloads again", async () => {
    const { policy, newDocument, state } = memoryPolicy();
    void loadSurface(failed, policy);
    await Promise.resolve();
    state.now += RELOAD_WINDOW_MS;
    expect(await pendingFor(loadSurface(failed, newDocument()))).toBe("pending");
    expect(state.reloads).toBe(2);
  });

  it("R3 never reloads without a usable guard", async () => {
    for (const options of [{ storage: false }, { throwing: true }]) {
      const { policy, state } = memoryPolicy(options);
      await expect(loadSurface(failed, policy)).rejects.toThrow(TypeError);
      expect(state.reloads).toBe(0);
      // R6 with unusable storage: the explicit action still works once.
      policy.reloadByUser();
      policy.reloadByUser();
      expect(state.reloads).toBe(1);
    }
  });

  it("R4 a successful load clears the record so a later transient may reload", async () => {
    const { policy, newDocument, state, values } = memoryPolicy();
    void loadSurface(failed, policy);
    await Promise.resolve();
    const afterReload = newDocument();
    const module = { default: "surface" };
    await expect(loadSurface(() => Promise.resolve(module), afterReload)).resolves.toBe(module);
    expect(values.has(SURFACE_RELOAD_KEY)).toBe(false);
    expect(await pendingFor(loadSurface(failed, afterReload))).toBe("pending");
    expect(state.reloads).toBe(2);
  });
});
