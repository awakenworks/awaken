// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: A tab-local guard bounds recovery from a failed console module load.
// @formal reason: The R1-R4 tests exercise storage, retry limits, and successful loads.
import { lazy, type ComponentType } from "react";
import { createSurfaceReload } from "./surface-reload";

const browserReload = createSurfaceReload();

export function reloadSurfaceByUser(): void {
  browserReload.reloadByUser();
}

/** Load a surface module and bound automatic document reloads after failure. */
export function loadSurface<T>(
  load: () => Promise<T>,
  reload = browserReload,
): Promise<T> {
  return load().then(
    (module) => {
      reload.settle();
      return module;
    },
    (error: unknown) => {
      // The reload replaces this document; staying pending keeps the error
      // boundary from flashing a failure the reload is about to repair.
      if (reload.tryReload()) return new Promise<T>(() => {});
      throw error;
    },
  );
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- React.lazy's own constraint
export function lazySurface<T extends ComponentType<any>>(load: () => Promise<{ default: T }>) {
  return lazy(() => loadSurface(load));
}
