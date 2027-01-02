import assert from "node:assert/strict";
import { readdir } from "node:fs/promises";
import { test } from "node:test";

import { arrow } from "../lib/arrows.ts";
import { capture, captures, source } from "../lib/captures.ts";
import type { CaptureName } from "../lib/captures.ts";

const isCapture = (name: string): name is CaptureName =>
  Object.hasOwn(captures, name);

await test("Every capture has each picture a browser can ask for, and no other", async () => {
  const wanted = Object.keys(captures)
    .filter(isCapture)
    .flatMap((name) => {
      const { moving, slim } = capture(name);
      const widths = slim ? (["wide", "slim"] as const) : (["wide"] as const);
      return widths.flatMap((width) =>
        (["light", "dark"] as const).flatMap((theme) =>
          (moving ? [false, true] : [false]).map((still) =>
            source(name, width, theme, still)
          )
        )
      );
    });
  const files = await readdir("public/media/app");
  assert.deepEqual(
    files.map((file) => `/media/app/${file}`).toSorted(),
    wanted.toSorted()
  );
});

await test("Arrow keys wrap around a list, and other keys do nothing", () => {
  assert.equal(arrow("ArrowDown", 7, 8), 0);
  assert.equal(arrow("ArrowUp", 0, 8), 7);
  assert.equal(arrow("ArrowRight", 2, 8), 3);
  assert.equal(arrow("ArrowLeft", 2, 8), 1);
  assert.equal(arrow("Home", 5, 8), 0);
  assert.equal(arrow("End", 5, 8), 7);
  assert.equal(arrow("Tab", 5, 8), undefined);
});
