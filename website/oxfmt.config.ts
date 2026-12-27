import { defineConfig } from "oxfmt";
import ultracite from "ultracite/oxfmt";

export default defineConfig({
  ...ultracite,
  ignorePatterns: [
    ...(ultracite.ignorePatterns ?? []),
    "playwright-report",
    "test-results",
    "public",
    "/tour/**",
    "dist",
    "next-env.d.ts",
  ],
});
