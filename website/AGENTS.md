<!-- BEGIN:nextjs-agent-rules -->

## This is NOT the Next.js you know

This version has breaking changes — APIs, conventions, and file structure may all differ from your training data. Read the relevant guide in `node_modules/next/dist/docs/` (resolved from this file's directory; in monorepos the `next` package may not be visible from the repo root) before writing any code. Heed deprecation notices.

<!-- END:nextjs-agent-rules -->

## Viewer website

Run npm commands here. The parent Rust gates apply before commits. The editable film in `tour/` has its own lockfile, renderer and checks.

Read `node_modules/effect/AGENTS.md` completely before writing Effect code. Follow the linked examples as needed and check `node_modules/effect/src` for APIs the guide does not cover.

Keep the release program in `server/`. The runtime supplies the HTTP client. Pages receive plain data. Keep Effect, network access and deployment settings out of browser code and `lib/`. Never trust download destinations from an API payload. Test changes to the package contract against the app release workflow.
