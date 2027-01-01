import assert from "node:assert/strict";
import { Buffer } from "node:buffer";
import { createHmac, randomBytes } from "node:crypto";
import { Readable } from "node:stream";
import { test } from "node:test";

import { ConfigProvider, Effect } from "effect";
import { FetchHttpClient } from "effect/http";

import { packages } from "../lib/downloads.ts";
import { releaseWebhook } from "../server/webhook.ts";

const key = randomBytes(32).toString("hex");
const delivery = {
  action: "published",
  repository: {
    id: 1_469_179_609,
    full_name: "seandearnaley/strikebrain-viewer",
  },
  release: {
    tag_name: "v0.20.0",
    draft: false,
    prerelease: false,
    name: "Viewer ⚡",
  },
};
const payload = JSON.stringify(delivery);
const signature = (body: string) =>
  `sha256=${createHmac("sha256", key).update(body).digest("hex")}`;
const feed = (version: string) => ({
  ...delivery.release,
  tag_name: `v${version}`,
  assets: Object.values(packages(version)).map((url) => ({
    name: url.split("/").at(-1),
    size: 1000,
    state: "uploaded",
    browser_download_url: url,
  })),
});

const send = async ({
  body = payload,
  event = "release",
  signed = signature(body),
  env = { GITHUB_RELEASE_WEBHOOK_SECRET: key },
  versions = ["0.20.0"],
  fail = false,
}: {
  body?: string;
  event?: string;
  signed?: string;
  env?: Record<string, string>;
  versions?: string[];
  fail?: boolean;
} = {}) => {
  let lookups = 0;
  let refreshes = 0;
  const bytes = Buffer.from(body);
  const stream = Readable.from([bytes.subarray(0, -4), bytes.subarray(-4)]);
  const result = await Effect.runPromise(
    releaseWebhook(
      { "x-github-event": event, "x-hub-signature-256": signed },
      stream,
      async () => {
        refreshes += 1;
        if (fail) {
          throw new Error("Refresh failed");
        }
        await Promise.resolve();
      }
    ).pipe(
      Effect.provideService(
        ConfigProvider.ConfigProvider,
        ConfigProvider.fromEnv({ env })
      ),
      Effect.provide(FetchHttpClient.layer),
      Effect.provideService(FetchHttpClient.Fetch, async () => {
        const version = versions[Math.min(lookups, versions.length - 1)];
        lookups += 1;
        return await Promise.resolve(Response.json(feed(version)));
      })
    )
  );
  return [result, lookups, refreshes];
};

await test("Only a signed publication or promotion refreshes the homepage", async () => {
  assert.deepEqual(await send(), [200, 1, 1]);
  assert.deepEqual(
    await send({ body: JSON.stringify({ ...delivery, action: "released" }) }),
    [200, 1, 1]
  );
  assert.deepEqual(await send({ event: "ping", body: "{}" }), [204, 0, 0]);
  const ignored = [
    { action: "edited" },
    { action: "deleted" },
    { release: { ...delivery.release, prerelease: true } },
    { release: { ...delivery.release, draft: true } },
    { release: { ...delivery.release, tag_name: "v0.20.0-beta.1" } },
  ];
  assert.deepEqual(
    await Promise.all(
      ignored.map(
        async (change) =>
          await send({ body: JSON.stringify({ ...delivery, ...change }) })
      )
    ),
    ignored.map(() => [204, 0, 0])
  );
});

await test("Reject invalid deliveries before contacting GitHub or touching the cache", async () => {
  const invalid = ["", "sha256=zz", signature(`${payload} `)];
  assert.deepEqual(
    await Promise.all(invalid.map(async (signed) => await send({ signed }))),
    invalid.map(() => [401, 0, 0])
  );
  assert.deepEqual(await send({ env: {} }), [503, 0, 0]);
  assert.deepEqual(await send({ body: "!" }), [400, 0, 0]);
  assert.deepEqual(
    await send({
      body: JSON.stringify({
        ...delivery,
        repository: { ...delivery.repository, id: 1 },
      }),
    }),
    [400, 0, 0]
  );
  assert.deepEqual(
    await send({ body: "a".repeat(1024 * 1024 + 1) }),
    [413, 0, 0]
  );
});

await test("Wait for the tag to be latest and report failures for redelivery", async () => {
  assert.deepEqual(await send({ versions: ["0.19.1", "0.20.0"] }), [200, 2, 1]);
  assert.deepEqual(await send({ versions: ["0.21.0"] }), [503, 3, 0]);
  assert.deepEqual(await send({ fail: true }), [503, 1, 1]);
});
