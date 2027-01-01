import { createRequire } from "node:module";

import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";

import { chapters } from "../lib/chapters.ts";

declare global {
  interface Window {
    axe: typeof import("axe-core");
  }
}

const landing = async (page: Page) => {
  await page.goto("/");
  await expect(page.locator(".motion")).toBeVisible();
};
const accessibility = async (page: Page) => {
  const visible = page.locator(".showcase,.transcript");
  await expect(visible).toHaveCSS("opacity", "1");
  await expect
    .poll(
      async () =>
        await page
          .locator("details[open] .body,dialog[open]")
          .evaluateAll((items) =>
            items.every((item) => getComputedStyle(item).opacity === "1")
          )
    )
    .toBe(true);
  await page.addScriptTag({
    path: createRequire(import.meta.url).resolve("axe-core"),
  });
  const violations = await page.evaluate(async () => {
    const report = await window.axe.run();
    return report.violations.map((v) => [v.id, v.nodes.map((n) => n.target)]);
  });
  expect(violations).toEqual([]);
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
  await page.locator(".glass").click();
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
  await page.locator(".time[data-time='46']").click();
  await playing(page, 46);
  await page.getByRole("combobox").selectOption("61");
  await playing(page, 61);
  await expect(page.locator(".next")).toBeDisabled();
  await page.getByRole("button", { name: "Close tour" }).click();
  await page.locator(".watch-search[data-time]").click();
  await playing(page, 26);
});

test("The galleries, arrow keys, preview zoom and sample folder work", async ({
  page,
}) => {
  await landing(page);
  const exercise = async (group: string) => {
    const section = page.locator(group);
    const options = await section.locator("[data-view]").all();
    await Array.fromAsync(options, async (item) => {
      await item.click();
      await expect(item).toHaveAttribute("aria-pressed", "true");
      const key = await item.getAttribute("data-view");
      await expect(section.locator("img")).toHaveAttribute(
        "src",
        `/media/${key}.webp`
      );
      await expect(section.locator(".screen")).toHaveAttribute(
        "href",
        `/media/${key}.webp`
      );
      await section.locator("img").evaluate(async (img) => {
        if (img instanceof HTMLImageElement) {
          await img.decode();
        }
      });
    });
  };
  await exercise(".discovery");
  await exercise(".showcase");
  await page.locator(".modes [data-view=pin]").press("ArrowRight");
  await expect(page.locator("[data-view=stage]")).toHaveAttribute(
    "aria-pressed",
    "true"
  );
  await page.locator(".showcase .screen").click();
  await page.locator(".canvas img").evaluate(async (img) => {
    if (img instanceof HTMLImageElement) {
      await img.decode();
    }
  });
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

test("Links, menus, all feature sections and the transcript are accessible", async ({
  page,
  isMobile,
}) => {
  await landing(page);
  if (isMobile) {
    await page.locator(".menu").tap();
    await expect(page.locator("#nav")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.locator("#nav")).toBeHidden();
    await page.locator(".menu").tap();
    await page.locator("#nav a[href='#embeddings']").tap();
    await expect(page.locator("#nav")).toBeHidden();
    await expect(page).toHaveURL(/#embeddings$/u);
  }
  await accessibility(page);
  const summaries = await page.locator("summary").all();
  await Array.fromAsync(summaries, async (summary) => {
    await summary.click({ position: { x: 12, y: 20 } });
  });
  await expect(page.locator("details[open]")).toHaveCount(chapters.length);
  await page.locator("details img").evaluateAll(
    async (images) =>
      await Promise.all(
        images.map(async (img) => {
          if (img instanceof HTMLImageElement) {
            await img.decode();
          }
        })
      )
  );
  await accessibility(page);
  await page.locator(".body a[href$='model.webp']").click();
  await expect(page.locator("#lightbox")).toBeVisible();
  await page.keyboard.press("Escape");
  await page.locator(".actions .button[href='#download']").click();
  await expect(page).toHaveURL(/#download$/u);
  await expect(
    page.locator(".systems a[href*='/releases/download/']")
  ).toHaveCount(5);
  await page.locator(".more").getByText("Read the tour").click();
  await expect(page).toHaveURL(/\/tour$/u);
  await expect(page.locator("h2 a")).toHaveCount(chapters.length);
  await accessibility(page);
  await page.locator(".brand").click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(
    "All your files. One viewer."
  );
});
const changes = async (page: Page) =>
  await page.locator(".intro canvas").evaluate(async (canvas) => {
    if (!(canvas instanceof HTMLCanvasElement)) {
      throw new TypeError("Missing field");
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      throw new Error("Missing canvas");
    }
    const strip = () =>
      ctx.getImageData(0, 0, Math.floor(canvas.width * 0.18), canvas.height)
        .data;
    const before = strip();
    if (!before.some((v) => v > 0)) {
      throw new Error("Empty field");
    }
    const { promise, resolve } = Promise.withResolvers<number>();
    const start = performance.now();
    const frame = (now: number) => {
      if (now - start >= 200) {
        resolve(now);
      } else {
        requestAnimationFrame(frame);
      }
    };
    requestAnimationFrame(frame);
    await promise;
    return strip().some((value, i) => value !== before[i]);
  });

const picture = async (page: Page) =>
  await page.locator(".intro canvas").evaluate((canvas) => {
    if (!(canvas instanceof HTMLCanvasElement)) {
      throw new TypeError("Missing field");
    }
    return canvas.toDataURL();
  });

test("Motion can be paused and follows changes to reduced motion", async ({
  page,
}) => {
  await landing(page);
  const control = page.locator(".motion");
  await expect.poll(async () => await changes(page)).toBe(true);
  await control.click();
  await expect(control).toHaveAccessibleName("Play background animation");
  expect(await changes(page)).toBe(false);
  const still = await picture(page);
  await page.emulateMedia({ reducedMotion: "reduce" });
  await expect(control).toBeHidden();
  expect(await changes(page)).toBe(false);
  expect((await picture(page)) === still).toBe(true);
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await control.click();
  await expect.poll(async () => await changes(page)).toBe(true);
  await page.emulateMedia({ reducedMotion: "reduce" });
  await expect(control).toBeHidden();
  expect(await changes(page)).toBe(false);
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await expect(control).toBeVisible();
  await expect.poll(async () => await changes(page)).toBe(true);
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
  await expect(page.locator(".glass")).toHaveAttribute("href", /tour\.mp4$/u);
  await page.locator(".more").getByText("Read the tour").click();
  await expect(page.locator("h2 a")).toHaveCount(chapters.length);
  await context.close();
});
