import { Config, Effect, Schema } from "effect";
import { HttpClient, HttpClientResponse } from "effect/http";
import { PHASE_PRODUCTION_BUILD } from "next/constants.js";

import { fallbackVersion, packages } from "../lib/downloads.ts";

const endpoint =
  "https://api.github.com/repos/seandearnaley/strikebrain-viewer/releases/latest";
export const stableTag = Schema.String.check(
  Schema.isPattern(/^v(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$/u)
);
const Release = Schema.Struct({
  draft: Schema.Literal(false),
  prerelease: Schema.Literal(false),
  tag_name: stableTag,
  assets: Schema.Array(
    Schema.Struct({
      name: Schema.String,
      size: Schema.Int.check(Schema.isGreaterThan(0)),
      browser_download_url: Schema.String,
      state: Schema.Literal("uploaded"),
    })
  ),
});

export class InvalidRelease extends Schema.TaggedError<
  InvalidRelease,
  { readonly brand: unique symbol }
>()("InvalidRelease", { version: Schema.String }) {}

export const selectRelease = Effect.fn("selectRelease")(function* (
  release: typeof Release.Type
) {
  const version = release.tag_name.slice(1);
  const required = Object.values(packages(version));
  const ready = required.every((url) =>
    release.assets.some(
      (asset) =>
        asset.browser_download_url === url && url.endsWith(`/${asset.name}`)
    )
  );
  if (
    !ready ||
    version.localeCompare(fallbackVersion, "en", { numeric: true }) < 0
  ) {
    return yield* new InvalidRelease({ version });
  }
  return version;
});

export const latest = Effect.gen(function* () {
  const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient);
  const release = yield* client
    .get(endpoint, {
      headers: {
        accept: "application/vnd.github+json",
        "user-agent": "strikebrain-viewer-website",
      },
    })
    .pipe(Effect.flatMap(HttpClientResponse.schemaBodyJson(Release)));
  return yield* selectRelease(release);
}).pipe(Effect.timeout("5 seconds"));

// Once the site is up, Next keeps serving a page whose refresh fails. A build
// and a development server have no earlier page to keep.
export const downloadVersion = Effect.gen(function* () {
  const phase = yield* Config.String("NEXT_PHASE").pipe(Config.withDefault(""));
  const mode = yield* Config.String("NODE_ENV").pipe(Config.withDefault(""));
  return yield* phase === PHASE_PRODUCTION_BUILD || mode === "development"
    ? latest.pipe(
        Effect.catch((error) =>
          Effect.logWarning(
            `GitHub release unavailable (${error._tag}). Using v${fallbackVersion}.`
          ).pipe(Effect.as(fallbackVersion))
        )
      )
    : latest;
});
