import { createRequire } from "node:module";

import { expect, test } from "@playwright/test";
import type { Locator, Page } from "@playwright/test";

import { capture, source } from "../lib/captures.ts";
import type { CaptureName } from "../lib/captures.ts";
import { chapters } from "../lib/chapters.ts";

declare global {
  interface Window {
    axe: typeof import("axe-core");
    selections: string[];
  }
}

const landing = async (page: Page) => {
  await page.goto("/");
  await expect(page.locator(".files [aria-selected=true]")).toBeVisible();
};
const accessibility = async (page: Page) => {
  await page.addScriptTag({
    path: createRequire(import.meta.url).resolve("axe-core"),
  });
  const violations = await page.evaluate(async () => {
    const report = await window.axe.run();
    return report.violations.map((v) => [v.id, v.nodes.map((n) => n.target)]);
  });
  expect(violations).toEqual([]);
};
const decoded = async (image: Locator) => {
  await image.evaluate(async (img) => {
    if (img instanceof HTMLImageElement) {
      await img.decode();
    }
  });
};
const files: CaptureName[] = [
  "folder",
  "sound",
  "video",
  "photo",
  "pdf",
  "notes",
  "table",
  "code",
];
// Shows that the panel holds this file's capture, in the size and theme the visitor should get.
const shows = async (
  panel: Locator,
  name: CaptureName,
  width: "wide" | "slim",
  theme: "light" | "dark",
  still = false
) => {
  const image = panel.locator("img");
  await expect(image).toHaveAttribute("alt", capture(name).alt);
  await expect
    .poll(
      async () =>
        await image.evaluate((img) =>
          img instanceof HTMLImageElement ? img.currentSrc : undefined
        )
    )
    .toBe(new URL(source(name, width, theme, still), image.page().url()).href);
  await decoded(image);
};
const playing = async (page: Page, time: number) => {
  await expect(page.locator("#player")).toBeVisible();
  await expect
    .poll(
      async () =>
        await page.locator("video").evaluate((v, start) => {
          if (!(v instanceof HTMLVideoElement)) {
            throw new TypeError("Missing video");
          }
          return {
            width: v.videoWidth,
            playing: !v.paused,
            time:
              v.currentTime > start + 0.07 && v.currentTime < start + 5
                ? "in chapter"
                : v.currentTime,
            error: v.error?.message ?? null,
          };
        }, time)
    )
    .toEqual({ width: 1920, playing: true, time: "in chapter", error: null });
};

test("Loads the film on demand and seeks by chapter", async ({ page }) => {
  const videos: string[] = [];
  page.on("request", (r) => {
    if (r.url().endsWith(".mp4")) {
      videos.push(r.url());
    }
  });
  await landing(page);
  expect(videos).toEqual([]);
  await page.locator(".actions [data-time='0']").click();
  await playing(page, 0);
  await expect(page.locator(".prev")).toBeDisabled();
  await page.locator(".next").click();
  await playing(page, 9);
  await page.locator(".prev").click();
  await playing(page, 0);
  await page.getByRole("combobox").selectOption("26");
  await playing(page, 26);
  await expect(page.locator("video")).toHaveJSProperty("duration", 72);
  await accessibility(page);
  await page.keyboard.press("Escape");
  await expect(page.locator("#player")).toBeHidden();
  await expect(page.locator("video")).toHaveJSProperty("paused", true);
  await expect(page.locator("video")).not.toHaveAttribute("src");
  await page.locator(".watch[data-time='46']").click();
  await playing(page, 46);
  await page.getByRole("combobox").selectOption("61");
  await playing(page, 61);
  await expect(page.locator(".next")).toBeDisabled();
  await page.getByRole("button", { name: "Close tour" }).click();
  await page.locator(".watch[data-time='26']").click();
  await playing(page, 26);
});

test("The folder, example searches, preview zoom and sample download work", async ({
  page,
  isMobile,
}) => {
  const width = isMobile ? "slim" : "wide";
  await page.emulateMedia({ colorScheme: "dark" });
  await landing(page);
  const folder = page.locator("#file-panel");
  const rows = page.locator(".files [role=tab]");
  await expect(rows).toHaveCount(files.length);
  await rows.first().click();
  await shows(folder, "folder", width, "dark");
  await Array.fromAsync(files.entries(), async ([index, name]) => {
    await rows.nth(index).press("ArrowDown");
    const next = (index + 1) % files.length;
    await expect(rows.nth(next)).toBeFocused();
    await expect(rows.nth(next)).toHaveAttribute("aria-selected", "true");
    await shows(folder, files[next], width, "dark");
    await expect(rows.nth(index), name).toHaveAttribute("tabindex", "-1");
  });
  await rows.first().press("End");
  await shows(folder, "code", width, "dark");
  await rows.last().press("Home");
  await shows(folder, "folder", width, "dark");
  await page.emulateMedia({ colorScheme: "light" });
  await shows(folder, "folder", width, "light");

  const found = page.locator("#query-panel");
  const searches: [CaptureName, string, RegExp][] = [
    ["road", "winding forest road", /Hairpins\.jpg comes first/u],
    ["tent", "tent under the stars", /Basecamp\.jpg comes first/u],
    ["hiker", "hiker in orange", /photos of the hiker/u],
  ];
  await Array.fromAsync(searches, async ([name, query, result]) => {
    await page.getByRole("tab", { name: query }).click();
    await shows(found, name, width, "light");
    await expect(found.locator("p")).toHaveText(result);
  });

  await folder.locator(".screen").click();
  await decoded(page.locator(".canvas img"));
  await expect(page.locator(".canvas img")).toHaveAttribute(
    "src",
    new RegExp(`${source("folder", width, "light")}$`, "u")
  );
  await page.locator(".zoom").click();
  await expect(page.locator(".canvas")).toHaveClass(/zoomed/u);
  await accessibility(page);
  await page.locator(".detail").click();
  await expect(page.locator(".canvas")).toHaveClass("canvas");
  await page.getByRole("button", { name: "Close preview" }).click();
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    page.locator(".sample").click(),
  ]);
  expect(download.suggestedFilename()).toBe("Expedition.zip");
  expect(await download.failure()).toBeNull();
});

test("Links, menus, every capture and the transcript are accessible in both themes", async ({
  page,
  isMobile,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await landing(page);
  if (isMobile) {
    await page.locator(".menu").tap();
    await expect(page.locator("#nav")).toBeVisible();
    await accessibility(page);
    await page.keyboard.press("Escape");
    await expect(page.locator("#nav")).toBeHidden();
    await page.locator(".menu").tap();
    await page.locator("#nav").getByText("Search").tap();
    await expect(page.locator("#nav")).toBeHidden();
    await expect(page).toHaveURL(/#search$/u);
  }
  const images = page.locator("main img");
  await images.evaluateAll(async (all) => {
    await Promise.all(
      all.map(async (img) => {
        if (img instanceof HTMLImageElement) {
          img.loading = "eager";
          await img.decode();
        }
      })
    );
  });
  await accessibility(page);
  await page.emulateMedia({ colorScheme: "dark" });
  await accessibility(page);
  await page.locator(".actions .button[href='#download']").click();
  await expect(page).toHaveURL(/#download$/u);
  await expect(
    page.locator(".systems a[href*='/releases/download/']")
  ).toHaveCount(5);
  await page.locator("footer").getByText("Tour transcript").click();
  await expect(page).toHaveURL(/\/tour$/u);
  await expect(page.locator("h2 a")).toHaveCount(chapters.length);
  await accessibility(page);
  await page.locator(".mast .brand").click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(
    "Open the whole folder."
  );
});

// Every file that the list selected, in order, without anyone touching it.
const selections = async (page: Page) =>
  await page.evaluate(() => window.selections);
const watchSelections = async (page: Page) => {
  await page.addInitScript(() => {
    window.selections = [];
    new MutationObserver((changes) => {
      for (const { target } of changes) {
        if (
          target instanceof HTMLElement &&
          target.id.startsWith("file-") &&
          target.ariaSelected === "true"
        ) {
          window.selections.push(target.id.slice("file-".length));
        }
      }
    }).observe(document, {
      attributeFilter: ["aria-selected"],
      subtree: true,
    });
  });
};

test("The folder steps through its files once, until someone takes over", async ({
  page,
}) => {
  await watchSelections(page);
  await landing(page);
  await page.locator(".viewer").scrollIntoViewIfNeeded();
  await expect
    .poll(async () => await selections(page))
    .toEqual([...files.slice(1), "folder"]);
  await page.reload();
  await page.locator(".viewer").scrollIntoViewIfNeeded();
  await expect.poll(async () => await selections(page)).toContain("sound");
  const table = page.locator("#file-table");
  await table.click();
  await expect(table).toHaveAttribute("aria-selected", "true");
  const before = await selections(page);
  await page.waitForTimeout(1200);
  expect(await selections(page)).toEqual(before);
});

test("Reduced motion keeps the folder still and shows stills of sound, video and searches", async ({
  page,
  isMobile,
}) => {
  const width = isMobile ? "slim" : "wide";
  await page.emulateMedia({ reducedMotion: "reduce", colorScheme: "light" });
  await watchSelections(page);
  await landing(page);
  await page.locator(".viewer").scrollIntoViewIfNeeded();
  await page.waitForTimeout(1200);
  expect(await selections(page)).toEqual([]);
  const folder = page.locator("#file-panel");
  await page.locator("#file-sound").click();
  await shows(folder, "sound", width, "light", true);
  await page.locator("#file-video").click();
  await shows(folder, "video", width, "light", true);
  await page.locator("#query-hiker").scrollIntoViewIfNeeded();
  await shows(page.locator("#query-panel"), "hiker", width, "light", true);
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await shows(folder, "video", width, "light");
});

test("Reduced-motion layouts fit across phone, tablet and desktop sizes", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/");
  await page.evaluate(async () => {
    await document.fonts.ready;
  });
  const sizes = [
    [1440, 1030],
    [390, 844],
    [320, 640],
    [360, 740],
    [680, 375],
    [768, 1024],
    [890, 600],
    [1024, 768],
    [1280, 720],
    [1920, 1080],
  ];
  await Array.fromAsync(sizes, async ([width, height]) => {
    await page.setViewportSize({ width, height });
    await expect
      .poll(
        async () =>
          await page.evaluate(() => document.documentElement.scrollWidth)
      )
      .toBe(width);
    expect(await page.evaluate(() => document.getAnimations().length)).toBe(0);
  });
});

test("Byte ranges and navigation without JavaScript", async ({
  browser,
  request,
  baseURL,
}) => {
  const response = await request.get("/media/tour.mp4", {
    headers: { range: "bytes=4-7" },
  });
  expect(response.status()).toBe(206);
  const bytes = await response.body();
  expect(bytes.toString()).toBe("ftyp");
  const context = await browser.newContext({
    baseURL,
    javaScriptEnabled: false,
  });
  const page = await context.newPage();
  await page.goto("/");
  await expect(
    page.locator(".systems a[href*='/releases/download/']")
  ).toHaveCount(5);
  await expect(page.locator(".actions [data-time='0']")).toHaveAttribute(
    "href",
    /tour\.mp4$/u
  );
  await expect(page.locator("#file-panel .screen")).toHaveAttribute(
    "href",
    source("folder", "wide", "light")
  );
  await page.locator("footer").getByText("Tour transcript").click();
  await expect(page.locator("h2 a")).toHaveCount(chapters.length);
  await context.close();
});
