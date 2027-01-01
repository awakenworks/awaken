import { act, createElement, type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { ensureTestDom, FakeElement, FakeEvent } from "./dom-shim.js";

export { ensureTestDom, FakeElement, FakeEvent };

export interface RenderedTree {
  readonly container: FakeElement;
  readonly rerender: (element: ReactElement) => Promise<void>;
  readonly unmount: () => Promise<void>;
  readonly click: (el: FakeElement) => Promise<void>;
  readonly setInputValue: (el: FakeElement, value: string) => Promise<void>;
  readonly submitForm: (el: FakeElement) => Promise<void>;
}

export async function renderElement(element: ReactElement): Promise<RenderedTree> {
  const doc = ensureTestDom();
  const container = doc.createElement("div");
  doc.body.appendChild(container);
  let root: Root | undefined;

  await act(async () => {
    root = createRoot(container as unknown as Element);
    root.render(element);
  });

  return {
    container,
    async rerender(next: ReactElement) {
      await act(async () => {
        root?.render(next);
      });
    },
    async unmount() {
      await act(async () => {
        root?.unmount();
      });
      if (container.parentNode) {
        container.parentNode.removeChild(container);
      }
    },
    async click(el: FakeElement) {
      await act(async () => {
        el.dispatchEvent(
          new FakeEvent("click", { bubbles: true, cancelable: true }),
        );
      });
    },
    async setInputValue(el: FakeElement, value: string) {
      await act(async () => {
        const setter = Object.getOwnPropertyDescriptor(
          FakeElement.prototype,
          "value",
        )?.set;
        if (setter) {
          setter.call(el, value);
        } else {
          el.value = value;
        }
        el.dispatchEvent(new FakeEvent("input", { bubbles: true }));
        el.dispatchEvent(new FakeEvent("change", { bubbles: true }));
      });
    },
    async submitForm(el: FakeElement) {
      await act(async () => {
        el.dispatchEvent(
          new FakeEvent("submit", { bubbles: true, cancelable: true }),
        );
      });
    },
  };
}

export interface RenderedHook<TResult, TProps> {
  readonly result: { current: TResult };
  readonly rerender: (props: TProps) => Promise<void>;
  readonly unmount: () => Promise<void>;
}

export async function renderHook<TResult, TProps = undefined>(
  useValue: (props: TProps) => TResult,
  initialProps?: TProps,
): Promise<RenderedHook<TResult, TProps>> {
  const result = { current: undefined as unknown as TResult };

  function Probe({ hookProps }: { readonly hookProps: TProps }) {
    result.current = useValue(hookProps);
    return null;
  }

  const tree = await renderElement(
    createElement(Probe, { hookProps: initialProps as TProps }),
  );

  return {
    result,
    async rerender(nextProps: TProps) {
      await tree.rerender(createElement(Probe, { hookProps: nextProps }));
    },
    async unmount() {
      await tree.unmount();
    },
  };
}

export async function waitFor(
  assertion: () => void,
  timeoutMs = 2_000,
): Promise<void> {
  const start = Date.now();
  let lastError: unknown;
  while (Date.now() - start < timeoutMs) {
    try {
      assertion();
      return;
    } catch (err: unknown) {
      lastError = err;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
  }
  throw lastError ?? new Error("waitFor timed out");
}
