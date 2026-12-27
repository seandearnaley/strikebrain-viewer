import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { Effect } from "effect";
import { FetchHttpClient } from "effect/http";

import { chapters, timestamp } from "../lib/chapters.ts";
import { fallbackVersion, packages } from "../lib/downloads.ts";
import { downloadVersion } from "../server/release.ts";

const example = (version = "0.18.0") => ({
  draft: false,
  prerelease: false,
  tag_name: `v${version}`,
  assets: Object.values(packages(version)).map((url) => ({
    browser_download_url: url,
    name: url.split("/").at(-1),
    size: 1300,
    state: "uploaded",
  })),
});
const readVersion = async (payload: unknown, status = 200) =>
  await Effect.runPromise(
    downloadVersion.pipe(
      Effect.provide(FetchHttpClient.layer),
      Effect.provideService(FetchHttpClient.Fetch, async (url) => {
        assert.equal(
          new Request(url).url,
          "https://api.github.com/repos/seandearnaley/strikebrain-viewer/releases/latest"
        );
        return await Promise.resolve(Response.json(payload, { status }));
      })
    )
  );
await test("The newest complete release wins, including a new major version", async () => {
  assert.equal(await readVersion(example()), "0.18.0");
  assert.equal(await readVersion(example("1.0.0")), "1.0.0");
});
await test("Invalid, incomplete, unpublished or older releases keep the known packages", async () => {
  const partial = example();
  partial.assets.pop();
  const diverted = example();
  diverted.assets[0].browser_download_url = "https://example.org/untrusted.dmg";
  const zero = example();
  zero.assets[1].size = 0;
  const cases = [
    null,
    partial,
    diverted,
    zero,
    { ...example(), draft: true },
    { ...example(), prerelease: true },
    example("0.9.1"),
    example("0.23.4-beta.1"),
    example("2.1.0/other"),
  ];
  assert.deepEqual(
    await Promise.all(cases.map(async (value) => await readVersion(value))),
    cases.map(() => fallbackVersion)
  );
  assert.equal(await readVersion(example(), 503), fallbackVersion);
});
await test("The fallback matches the signed package naming contract", () => {
  const base =
    "https://github.com/seandearnaley/strikebrain-viewer/releases/download/v0.17.0/";
  assert.deepEqual(
    Object.values(packages(fallbackVersion)),
    [
      "Strikebrain-Viewer-0.17.0-macos-arm64.dmg",
      "Strikebrain-Viewer-0.17.0-windows-x64-setup.exe",
      "strikebrain-viewer-0.17.0-windows-x64.zip",
      "strikebrain-viewer_0.17.0_amd64.deb",
      "strikebrain-viewer-0.17.0-linux-x86_64.tar.gz",
      "SHA256SUMS",
    ].map((name) => base + name)
  );
});
await test("The chapter list agrees with Remotion and the film has its index first", async () => {
  const timeline = await readFile("tour/src/Composition.tsx", "utf-8");
  assert.deepEqual(
    chapters.map((c) => c.start),
    [0, 9, 17, 26, 38, 46, 54, 61]
  );
  assert.equal(timestamp(61), "1:01");
  for (const { start } of chapters.slice(1)) {
    assert.ok(timeline.includes(`from={${start} * fps}`));
  }
  const movie = await readFile("public/media/tour.mp4");
  assert.ok(
    movie.indexOf("moov") > 0 && movie.indexOf("moov") < movie.indexOf("mdat")
  );
  assert.ok(movie.includes("avc1"));
});
