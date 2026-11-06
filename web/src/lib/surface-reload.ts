// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: One tab-local guard bounds document reloads after a module load fails.
// @formal reason: Unit and browser cases exercise the guard before and after React mounts.

interface SurfaceReloadPolicy {
  storage(): Pick<Storage, "getItem" | "setItem" | "removeItem"> | undefined;
  reload(delayMs: number): void;
  now(): number;
}

// C1 the entry or route module failed; C2 the tab exhausted its two attempts
// within 30s; C3 tab storage is usable; C4 this document has committed a retry.
// R1=C1+!C2+C3+!C4 records an attempt and schedules its delay. R2=C1+C2
// and R3=C1+!C3 report the failure. R4 a successful module clears the guard
// when this document has no scheduled retry. R5 C4 preserves the pending retry.
// R6 an explicit reload starts a fresh recovery window. If storage is denied,
// that action still reloads once and automatic retries remain unavailable.
// The startup script inlines this function, so it must have no module dependencies.
export function createSurfaceReload(policy: SurfaceReloadPolicy = {
  storage: () => globalThis.sessionStorage,
  // Chromium can abort multiple module fetches across one burst of interface changes.
  reload: (delayMs) => {
    globalThis.setTimeout(() => globalThis.location.reload(), delayMs);
  },
  now: () => Date.now(),
}) {
  const key = "awaken.console.surfaceReloadAt";
  const windowMs = 30_000;
  const maxAttempts = 2;
  const delayStepMs = 1_000;
  let reloadScheduled = false;
  const clearAttempts = () => {
    try {
      policy.storage()?.removeItem(key);
    } catch {
      // An unavailable store could not have recorded a reload.
    }
  };
  return {
    tryReload(): boolean {
      if (reloadScheduled) return false;
      let attempt: number;
      try {
        const storage = policy.storage();
        if (!storage) return false;
        const now = policy.now();
        // Older documents recorded only the time of their first attempt.
        const [timestamp, count = "1"] = storage.getItem(key)?.split(":") ?? [];
        const previous = Number(timestamp);
        const used = Number(count);
        const inWindow = Number.isFinite(previous) && previous > 0 && now - previous < windowMs;
        if (inWindow && (!Number.isInteger(used) || used < 1 || used >= maxAttempts)) {
          return false;
        }
        attempt = inWindow ? used + 1 : 1;
        storage.setItem(key, `${inWindow ? previous : now}:${attempt}`);
      } catch {
        return false;
      }
      reloadScheduled = true;
      policy.reload(attempt * delayStepMs);
      return true;
    },
    settle(): void {
      // The failed surface stays pending until this document is replaced.
      if (!reloadScheduled) clearAttempts();
    },
    reloadByUser(): void {
      if (reloadScheduled) return;
      reloadScheduled = true;
      clearAttempts();
      policy.reload(0);
    },
  };
}
