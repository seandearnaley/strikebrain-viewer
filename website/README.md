# Strikebrain Viewer website

[The website](https://strikebrain.brainstrike.ai) lives next to the app so releases, screenshots and the guide can be reviewed together. This directory is a self-contained npm project. Use Node 26 and npm from here.

```sh
npm ci
npm run dev
```

Open <http://127.0.0.1:4617/>. To exercise the production build use `npm run build` and `npm start`. No app build, model, personal files, GitHub credentials or Vercel account are needed for local development.

## Architecture

- The [Next.js page](app/page.tsx) renders the React [overview](app/home.tsx) and passes it a verified release version. Both the overview and [transcript](app/tour/transcript.tsx) are prerendered. The page works with JavaScript disabled for downloads, chapter links and full-size captures.
- The [Effect program](server/release.ts) runs on the server. It uses the HTTP client provided by [the runtime](server/runtime.ts), a five-second timeout and a schema for GitHub’s latest release. The home page revalidates hourly on demand. The site requires a stable tag, all five packages and checksums at the expected repository URLs. When a request fails or a release is incomplete, a build uses [the pinned downloads](lib/downloads.ts) and a running site keeps the page it has. Update that version and the contract test after verifying a new release. Publishing the website cannot publish the app.
- Browser code receives plain data. The [colours](app/site.css) are the app's own, and the page follows the system's light or dark theme. [The folder](app/viewer.tsx) at the top is a tab list beside real captures. It steps through its files once when it comes into view, and stops as soon as someone uses it. It stays still with reduced motion or data saving on. [Each capture](app/capture.tsx) is a `<picture>`, so the browser picks the theme, the width and, for reduced motion, a still. Sound, video and searches are WebP animations that play once in under five seconds. [The speed chart](app/speed.tsx) is a table whose numbers come from the [app's measurements](../README.md#performance): update both together. The film loads on request.
- The [72-second tour](public/media/tour.mp4) is a web encode of the [Remotion project](tour/README.md). The renderer has its own lockfile and lint rules. The [artwork notes](ARTWORK.md) document the native captures and synthetic material.
- To reproduce the demo, unpack [the sample folder](public/media/Expedition.zip). Open Expedition in Viewer, install Balanced and its media encoder, index the folder, search for “hiker in orange” and select Images. The folder includes a deliberate copy in Archive/Prints. It contains no model or index.

## Checks

```sh
npm run lint
npm run typecheck
npm test
npm --prefix tour ci
npm --prefix tour run lint
npm run build
npx playwright install chromium webkit
npm run test:e2e
```

Ultracite runs Oxfmt and type-aware Oxlint. The npm prepare step adds Effect diagnostics to TypeScript 7 and Oxlint. Format with `npm run format`. The unit tests exercise the release program with a provided HTTP client, the import boundaries, chapter timings and the movie index. Playwright starts the production server on loopback and checks navigation, downloads, accessibility, responsive layouts, both themes, dialogs, reduced motion and video seeking. CI runs on macOS, with Chrome for H.264 playback and WebKit with mobile emulation: on Linux, WebKit plays video through GStreamer, not Apple's media stack.

## Deployment

Vercel project `brainstrike/strikebrain-viewer` tracks `seandearnaley/strikebrain-viewer` with `website` as its root directory. Vercel builds previews from branches and serves `main` at <https://strikebrain.brainstrike.ai>. Only the website dependencies are installed. The app and the Remotion renderer do not run on Vercel.

[Website CI](../.github/workflows/website.yml) checks the site and film on website pull requests and pushes to main. The repository's Rust checks still apply. Review the preview and all checks before merging. For a rollback, restore the previous verified production deployment in Vercel and revert the source change through a pull request.

### Release webhook

GitHub sends release events as JSON to `https://strikebrain.brainstrike.ai/api/github-release`. The [handler](pages/api/github-release.ts) uses the Pages API so `res.revalidate("/")` regenerates the homepage before it acknowledges a successful refresh. The hourly check remains a fallback for missed deliveries. Publishing requires no site commit or deploy.

The [Effect program](server/webhook.ts) verifies GitHub’s SHA-256 signature over the raw request body, checks the repository and accepts stable publications and promotions. It retries briefly while GitHub updates its latest release. Only a matching tag with all expected assets can trigger a refresh. Download URLs always come from the existing package definitions.

The repository webhook subscribes only to **Releases**, with TLS verification enabled. Its secret matches the production-only Vercel Secret `GITHUB_RELEASE_WEBHOOK_SECRET`. For rotation, generate 32 random bytes, encode as hex, update Vercel, redeploy production, then update the GitHub hook with the same value. Keep it out of source control and previews.

Use **Settings → Webhooks → Recent Deliveries** in GitHub to check delivery. A successful refresh returns 200. Pings and ignored actions return 204. A 503 means the site could not confirm or refresh the release, or the secret is missing. Verify the release and configuration, then redeliver the publication. The tests use an ephemeral secret and a simulated feed.
