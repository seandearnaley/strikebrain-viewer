# Strikebrain Viewer website

[The website](https://strikebrain.brainstrike.ai) lives next to the app so releases, screenshots and the guide can be reviewed together. This directory is a self-contained npm project. Use Node 26 and npm from here.

```sh
npm ci
npm run dev
```

Open <http://127.0.0.1:4617/>. To exercise the production build use `npm run build` and `npm start`. No app build, model, personal files, GitHub credentials or Vercel account are needed for local development.

## Architecture

- The [Next.js page](app/page.tsx) renders the React [overview](app/home.tsx) and passes it a verified release version. Both the overview and [transcript](app/tour/transcript.tsx) are prerendered. The page works with JavaScript disabled for downloads, chapter links and full-size captures.
- The [Effect program](server/release.ts) runs on the server. It uses the HTTP client provided by [the runtime](server/runtime.ts), a five-second timeout and a schema for GitHub’s latest release. The home page revalidates hourly on demand. The site requires a stable tag, all five packages and checksums at the expected repository URLs. A failed request or an incomplete release falls back to [the pinned downloads](lib/downloads.ts). Update that version and the contract test after verifying a new release. Publishing the website cannot publish the app.
- Browser code receives plain data. [The field](lib/field.ts) draws five sample search results in the header and download area. Pause it in the header or enable reduced motion. [The galleries](app/gallery.tsx) and [player](app/dialogs.tsx) respond to touch and keyboard input. The film loads on request.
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

Ultracite runs Oxfmt and type-aware Oxlint. The npm prepare step adds Effect diagnostics to TypeScript 7 and Oxlint. Format with `npm run format`. The unit tests exercise the release program with a provided HTTP client, the import boundaries, chapter timings and the movie index. Playwright starts the production server on loopback and checks navigation, downloads, accessibility, responsive layouts, dialogs, motion controls and video seeking. CI uses Chrome for H.264 playback and WebKit with mobile emulation.

## Deployment

Vercel project `brainstrike/strikebrain-viewer` tracks `seandearnaley/strikebrain-viewer` with `website` as its root directory. Vercel builds previews from branches and serves `main` at <https://strikebrain.brainstrike.ai>. Only the website dependencies are installed. The app and the Remotion renderer do not run on Vercel.

[Website CI](../.github/workflows/website.yml) checks the site and film on website pull requests and pushes to main. The repository's Rust checks still apply. Review the preview and all checks before merging. For a rollback, restore the previous verified production deployment in Vercel and revert the source change through a pull request.
