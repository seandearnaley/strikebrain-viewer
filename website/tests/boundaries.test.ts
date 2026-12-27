import assert from "node:assert/strict";
import { readFile, glob } from "node:fs/promises";
import { test } from "node:test";

await test("Browser and shared code stay independent of Effect and the release server", async () => {
  for await (const file of glob(["app/**/*.tsx", "lib/**/*.ts"])) {
    const source = await readFile(file, "utf-8");
    assert.doesNotMatch(source, /from ["']effect(?:\/|["'])/u, file);
    if (file.startsWith("lib/") || source.startsWith('"use client"')) {
      assert.doesNotMatch(source, /from ["'][^"']*\/server\//u, file);
    }
  }
});
