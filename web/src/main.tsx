// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The browser composition root installs routing, query state, and application context.
import "@awaken/ui/brand/styles.css";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { RouterProvider } from "react-router";
import { AppProvider } from "./lib/app-state";
import LocalSetupGate from "./components/app/LocalSetupGate";
import { router } from "./routes";
import "@awaken/ui/styles/preset-console.css";
import "@awaken/ui/styles/ai.css";
import "@awaken/ui/styles/family.css";
import "./styles/tokens.css";
import "./styles/base.css";
import "./styles/models.css";

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 30_000,
      retry: (failureCount, error) => {
        const status = (error as { status?: number }).status ?? 0;
        if (status >= 400 && status < 500) return false;
        return failureCount < 2;
      },
    },
    mutations: { retry: false },
  },
});

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <AppProvider>
        <LocalSetupGate>
          <RouterProvider router={router} />
        </LocalSetupGate>
      </AppProvider>
    </QueryClientProvider>
  </StrictMode>,
);
