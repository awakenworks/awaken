import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    environment: "node",
    setupFiles: ["./test/helpers/setup-dom.ts"],
    include: ["test/**/*.test.{ts,tsx}"],
  },
});
