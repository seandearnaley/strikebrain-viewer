#!/usr/bin/env python3
"""Render Casks/strikebrain-viewer.rb for seandearnaley/homebrew-tap."""

from __future__ import annotations

import argparse
import re
import sys

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


def render_cask(version: str, sha256: str) -> str:
    return f'''cask "strikebrain-viewer" do
  version "{version}"
  sha256 "{sha256}"

  url "https://github.com/seandearnaley/strikebrain-viewer/releases/download/v#{{version}}/Strikebrain-Viewer-#{{version}}-macos-arm64.dmg"
  name "Strikebrain Viewer"
  desc "Quick Look for whole folders: images, audio, video, PDFs, text and Mermaid"
  homepage "https://github.com/seandearnaley/strikebrain-viewer"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  depends_on arch: :arm64
  depends_on :macos

  app "Strikebrain Viewer.app"

  zap trash: [
    "~/Library/Application Support/ai.brainstrike.viewer",
    "~/Library/Caches/ai.brainstrike.viewer",
    "~/Library/Logs/ai.brainstrike.viewer",
    "~/Library/Preferences/ai.brainstrike.viewer.plist",
    "~/Library/Saved Application State/ai.brainstrike.viewer.savedState",
  ]
end
'''


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release semver, e.g. 0.15.0")
    parser.add_argument(
        "--sha256",
        required=True,
        help="64-hex SHA256 of Strikebrain-Viewer-<version>-macos-arm64.dmg",
    )
    args = parser.parse_args()

    sha256 = args.sha256.lower()
    if not SEMVER_RE.match(args.version):
        print(f"error: invalid semver version: {args.version!r}", file=sys.stderr)
        return 1
    if not SHA256_RE.match(sha256):
        print(f"error: invalid sha256: {args.sha256!r}", file=sys.stderr)
        return 1

    sys.stdout.write(render_cask(args.version, sha256))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
