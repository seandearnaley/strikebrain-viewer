import { Buffer } from "node:buffer";
import { createHmac, timingSafeEqual } from "node:crypto";
import type { IncomingHttpHeaders } from "node:http";

import {
  Config,
  Effect,
  Option,
  Redacted,
  Schedule,
  Schema,
  Stream,
} from "effect";

import { latest, stableTag } from "./release.ts";

const maxBytes = 1024 * 1024;
const signaturePattern = /^sha256=[\da-f]{64}$/u;
const decodeRelease = Schema.decodeUnknownOption(
  Schema.fromJsonString(
    Schema.Struct({
      action: Schema.String,
      repository: Schema.Struct({
        id: Schema.Literal(1_469_179_609),
        full_name: Schema.Literal("seandearnaley/strikebrain-viewer"),
      }),
      release: Schema.Struct({
        tag_name: Schema.String,
        draft: Schema.Boolean,
        prerelease: Schema.Boolean,
      }),
    })
  )
);

const signedBody = Effect.fn("signedBody")(function* (
  headers: IncomingHttpHeaders,
  body: AsyncIterable<Uint8Array>
) {
  const key = yield* Config.Redacted("GITHUB_RELEASE_WEBHOOK_SECRET");
  if (Redacted.value(key).length < 32) {
    return yield* Effect.fail(503);
  }
  const signature = headers["x-hub-signature-256"];
  if (typeof signature !== "string" || !signaturePattern.test(signature)) {
    return yield* Effect.fail(401);
  }
  if (Number(headers["content-length"]) > maxBytes) {
    return yield* Effect.fail(413);
  }
  const chunks: Uint8Array[] = [];
  let size = 0;
  yield* Stream.fromAsyncIterable(body, () => 400).pipe(
    Stream.runForEach((chunk) => {
      size += chunk.byteLength;
      if (size > maxBytes) {
        return Effect.fail(413);
      }
      chunks.push(chunk);
      return Effect.void;
    })
  );
  const bytes = Buffer.concat(chunks, size);
  const mac = createHmac("sha256", Redacted.value(key)).update(bytes).digest();
  if (!timingSafeEqual(mac, Buffer.from(signature.slice(7), "hex"))) {
    return yield* Effect.fail(401);
  }
  return bytes;
});

const published = Effect.fn("published")(function* (tag: string) {
  const version = yield* latest;
  if (tag !== `v${version}`) {
    return yield* Effect.fail(503);
  }
  return version;
});

export const releaseWebhook = Effect.fn("releaseWebhook")(
  function* (
    headers: IncomingHttpHeaders,
    body: AsyncIterable<Uint8Array>,
    refresh: () => Promise<void>
  ) {
    const bytes = yield* signedBody(headers, body);
    if (headers["x-github-event"] !== "release") {
      return 204;
    }
    const delivery = decodeRelease(bytes.toString("utf-8"));
    if (Option.isNone(delivery)) {
      return 400;
    }
    const { action, release } = delivery.value;
    if (
      (action !== "published" && action !== "released") ||
      release.draft ||
      release.prerelease ||
      !Schema.is(stableTag)(release.tag_name)
    ) {
      return 204;
    }
    yield* published(release.tag_name).pipe(
      Effect.retry({ times: 2, schedule: Schedule.spaced("750 millis") })
    );
    yield* Effect.tryPromise(refresh);
    return 200;
  },
  Effect.timeout("8 seconds"),
  Effect.catch((error) =>
    Effect.succeed(typeof error === "number" ? error : 503)
  )
);
