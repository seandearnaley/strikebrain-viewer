#!/usr/bin/env python3
"""Generate WinGet 1.10.0 multi-file manifests for Strikebrain Viewer."""

from __future__ import annotations

import argparse
import datetime as dt
import pathlib
import re
import sys

PACKAGE_ID = "SeanDearnaley.StrikebrainViewer"
PUBLISHER = "Sean Dearnaley"
PACKAGE_NAME = "Strikebrain Viewer"
PRODUCT_CODE = "ai.brainstrike.viewer_is1"
REPO_URL = "https://github.com/seandearnaley/strikebrain-viewer"
MANIFEST_VERSION = "1.10.0"

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
DATE_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$")


def render_version_manifest(version: str) -> str:
    return f"""# Created by packaging/winget/generate.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.{MANIFEST_VERSION}.schema.json

PackageIdentifier: {PACKAGE_ID}
PackageVersion: {version}
DefaultLocale: en-US
ManifestType: version
ManifestVersion: {MANIFEST_VERSION}
"""


def render_installer_manifest(
    version: str, sha256: str, release_date: str, display_name: str
) -> str:
    installer_url = (
        f"{REPO_URL}/releases/download/v{version}/"
        f"Strikebrain-Viewer-{version}-windows-x64-setup.exe"
    )
    sha256_upper = sha256.upper()
    return f"""# Created by packaging/winget/generate.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.{MANIFEST_VERSION}.schema.json

PackageIdentifier: {PACKAGE_ID}
PackageVersion: {version}
InstallerLocale: en-US
MinimumOSVersion: 10.0.17763.0
InstallerType: inno
Scope: user
UpgradeBehavior: install
ReleaseDate: {release_date}
ProductCode: {PRODUCT_CODE}
AppsAndFeaturesEntries:
- DisplayName: {display_name}
  Publisher: {PUBLISHER}
  DisplayVersion: {version}
  ProductCode: {PRODUCT_CODE}
  InstallerType: inno
Installers:
- Architecture: x64
  InstallerUrl: {installer_url}
  InstallerSha256: {sha256_upper}
ManifestType: installer
ManifestVersion: {MANIFEST_VERSION}
"""


def render_locale_manifest(version: str) -> str:
    return f"""# Created by packaging/winget/generate.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.{MANIFEST_VERSION}.schema.json

PackageIdentifier: {PACKAGE_ID}
PackageVersion: {version}
PackageLocale: en-US
Publisher: {PUBLISHER}
PublisherUrl: {REPO_URL}
PublisherSupportUrl: {REPO_URL}/issues
Author: {PUBLISHER}
PackageName: {PACKAGE_NAME}
PackageUrl: {REPO_URL}
License: MIT OR Apache-2.0
LicenseUrl: {REPO_URL}/blob/main/LICENSE-MIT
Copyright: Copyright (c) 2026 Sean Dearnaley
ShortDescription: Quick Look for whole folders — images, audio, video, PDFs, text and Mermaid.
Description: |-
  Strikebrain Viewer is a native, local-first desktop viewer for folders of images,
  audio, video, PDFs, tables, Markdown, Mermaid diagrams, and code. It supports
  instant full-text search, optional offline multimodal semantic search, a 2D
  Semantic Atlas, disk-true Storage analysis, and reversible file organization.
Moniker: strikebrain-viewer
Tags:
- file-viewer
- quick-look
- image-viewer
- audio
- video
- pdf
- markdown
- mermaid
- semantic-search
- rust
ReleaseNotesUrl: {REPO_URL}/releases/tag/v{version}
Documentations:
- DocumentLabel: User Guide
  DocumentUrl: {REPO_URL}/blob/main/docs/GUIDE.md
ManifestType: defaultLocale
ManifestVersion: {MANIFEST_VERSION}
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release semver, e.g. 0.15.0")
    parser.add_argument("--sha256", required=True, help="64-hex SHA256 of windows-x64-setup.exe")
    parser.add_argument(
        "--date",
        default=dt.date.today().isoformat(),
        help="Release date YYYY-MM-DD (default: today)",
    )
    parser.add_argument(
        "--display-name",
        default=PACKAGE_NAME,
        help="ARP DisplayName written by Inno Setup (default: Strikebrain Viewer)",
    )
    parser.add_argument(
        "--out",
        required=True,
        help="Output root directory (creates manifests/s/SeanDearnaley/StrikebrainViewer/<version>/)",
    )
    args = parser.parse_args()

    if not SEMVER_RE.match(args.version):
        print(f"error: invalid semver version: {args.version!r}", file=sys.stderr)
        return 1
    if not SHA256_RE.match(args.sha256):
        print(f"error: invalid sha256: {args.sha256!r}", file=sys.stderr)
        return 1
    if not DATE_RE.match(args.date):
        print(f"error: invalid date: {args.date!r}", file=sys.stderr)
        return 1

    target = (
        pathlib.Path(args.out)
        / "manifests"
        / "s"
        / "SeanDearnaley"
        / "StrikebrainViewer"
        / args.version
    )
    target.mkdir(parents=True, exist_ok=True)

    files = {
        f"{PACKAGE_ID}.yaml": render_version_manifest(args.version),
        f"{PACKAGE_ID}.installer.yaml": render_installer_manifest(
            args.version, args.sha256, args.date, args.display_name
        ),
        f"{PACKAGE_ID}.locale.en-US.yaml": render_locale_manifest(args.version),
    }
    for name, content in files.items():
        with (target / name).open("w", encoding="utf-8", newline="\n") as fh:
            fh.write(content)
        print(f"wrote {target / name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
