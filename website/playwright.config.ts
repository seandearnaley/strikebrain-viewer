import { defineConfig } from "@playwright/test";

const ci = Boolean(process.env.CI);
const url = "http://127.0.0.1:4641";
export default defineConfig({
  testDir: "./e2e",
  forbidOnly: ci,
  fullyParallel: true,
  workers: 2,
  reporter: ci ? [["github"], ["list"]] : "list",
  use: { baseURL: url, trace: "retain-on-failure" },
  projects: [
    {
      name: "desktop",
      use: {
        browserName: "chromium",
        channel: ci ? "chrome" : "chromium",
        viewport: { width: 1440, height: 1030 },
      },
    },
    {
      name: "phone",
      use: {
        browserName: "webkit",
        hasTouch: true,
        isMobile: true,
        viewport: { width: 390, height: 844 },
        deviceScaleFactor: 2,
      },
    },
  ],
  webServer: {
    command: "npm run start -- --hostname 127.0.0.1 --port 4641",
    url,
  },
});
