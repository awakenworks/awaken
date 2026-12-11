// Server-only runtime guard and typed errors for @awaken/server.

export class AwakenBrowserUsageError extends Error {
  constructor() {
    super(
      "@awaken/server must only run on a trusted backend; never expose AWAKEN_API_KEY in a browser. Issue a short-lived client token via your backend instead.",
    );
    this.name = "AwakenBrowserUsageError";
  }
}

export class AwakenValidationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AwakenValidationError";
  }
}

export interface ProblemDetails {
  readonly type?: string;
  readonly title?: string;
  readonly status?: number;
  readonly detail?: string;
}

export class AwakenApiError extends Error {
  readonly status: number;
  readonly title: string;
  readonly detail: string;
  readonly type: string;

  constructor(status: number, problem: ProblemDetails) {
    const title = problem.title?.trim() || `HTTP ${status}`;
    const detail = problem.detail?.trim() || title;
    super(`Awaken API error (${status}): ${detail}`);
    this.name = "AwakenApiError";
    this.status = status;
    this.title = title;
    this.detail = detail;
    this.type = problem.type?.trim() || "about:blank";
  }
}

export type RuntimeEnvironmentProbe = () => {
  readonly hasWindow: boolean;
  readonly hasDocument: boolean;
};

const defaultRuntimeProbe: RuntimeEnvironmentProbe = () => {
  const g = globalThis as Record<string, unknown>;
  return {
    hasWindow: typeof g["window"] !== "undefined",
    hasDocument: typeof g["document"] !== "undefined",
  };
};

/**
 * Fail closed if @awaken/server is accidentally imported or instantiated in a
 * browser runtime where AWAKEN_API_KEY must never exist.
 */
export function assertServerRuntime(
  probe: RuntimeEnvironmentProbe = defaultRuntimeProbe,
): void {
  const env = probe();
  if (env.hasWindow || env.hasDocument) {
    throw new AwakenBrowserUsageError();
  }
}
