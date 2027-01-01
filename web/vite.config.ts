import { assertNoCircularChunksPlugin, brandAppearancePlugin, brandFaviconPlugin, classifyAwakenUiChunk } from "@awaken/ui/brand/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";
import { createSurfaceReload } from "./src/lib/surface-reload";

function watchConsoleEntry(entryPath: string | null, tryReload: () => boolean) {
  function onEntryEvent(event: Event) {
    const script = event.target;
    if (!(script instanceof HTMLScriptElement) || script.type !== "module") return;
    const isEntry = entryPath === null
      ? script.hasAttribute("data-awaken-entry")
      : script.src === new URL(entryPath, location.href).href;
    if (!isEntry) return;

    window.removeEventListener("error", onEntryEvent, true);
    window.removeEventListener("load", onEntryEvent, true);
    if (event.type !== "error" || tryReload()) return;

    const message = document.createElement("p");
    message.setAttribute("role", "alert");
    message.textContent = "Awaken Agents could not load. Reload this page to try again.";
    document.getElementById("root")?.replaceChildren(message);
  }
  window.addEventListener("error", onEntryEvent, true);
  window.addEventListener("load", onEntryEvent, true);
}

const consoleEntryRecovery: Plugin = {
  name: "awaken-console-entry-recovery",
  transformIndexHtml(_html, { chunk }) {
    // A failed eager import prevents React and the route loader from running.
    // Install the same reload guard from the HTML before any module is requested.
    const entryPath = chunk ? `/${chunk.fileName}` : null;
    return [{
      tag: "script",
      injectTo: "head-prepend",
      children: `(${watchConsoleEntry})(${JSON.stringify(entryPath)}, (${createSurfaceReload})().tryReload);`,
    }];
  },
};

// The console talks to awaken-server (management mode). Every API path
// is proxied verbatim — the client's paths ARE the wire paths, so the dev
// proxy is pure passthrough and production can serve the SPA from the same
// origin as the API.
const BACKEND = process.env.AWAKEN_HTTP_URL ?? "http://127.0.0.1:38080";
const backendOrigin = new URL(BACKEND).origin;
const apiProxy = () => ({
  target: BACKEND,
  changeOrigin: true,
  // Self-managed local sign-in validates both Host and Origin. The browser's
  // dev-server Origin is not the API authority, so project it to the same
  // backend origin that production gets naturally from its same-origin SPA.
  configure(proxy: { on: (event: "proxyReq", listener: (request: { setHeader: (name: string, value: string) => void }) => void) => void }) {
    proxy.on("proxyReq", (request) => request.setHeader("origin", backendOrigin));
  },
});

export default defineConfig({
  // Static assets come from imports and the brand plugins. A missing public
  // directory cannot be a Cargo build input: it makes every build stale.
  publicDir: false,
  plugins: [
    react(),
    brandFaviconPlugin("agents"),
    brandAppearancePlugin("agents", { legacyStorageKeys: ["awaken.console.theme"] }),
    assertNoCircularChunksPlugin(),
    consoleEntryRecovery,
  ],
  build: {
    // A failed modulepreload can poison WebKit's cache across a reload
    // (https://bugs.webkit.org/show_bug.cgi?id=270357). Keep native lazy
    // imports and explicit reload recovery, without that preload optimization.
    modulePreload: false,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (!id.includes("node_modules")) return undefined;
          const uiChunk = classifyAwakenUiChunk(id, { reactPackages: ["react-router"] });
          if (uiChunk) return uiChunk;
          if (id.includes("/@tanstack/")) return "query-vendor";
          if (id.includes("/@ai-sdk/") || id.includes("/ai/")) return "assistant-vendor";
          return undefined;
        },
      },
    },
  },
  resolve: {
    dedupe: ["react", "react-dom"],
  },
  server: {
    host: "127.0.0.1",
    port: 3002,
    proxy: {
      "/.well-known": apiProxy(),
      "/v1": apiProxy(),
      "/projects": apiProxy(),
    },
  },
});
