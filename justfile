# Strikebrain Viewer tasks: https://just.systems/man/en/
# `just check` must pass before every commit. Bare `just` lists the recipes.

# List the recipes.
[default]
help:
    @just --list --unsorted

# Every gate, cheapest first; stops at the first failure.
[env("CARGO_BUILD_WARNINGS", "deny")]
check: lint && cov deps
    cargo clippy -p viewer --lib --bins
    cargo nextest run --workspace --profile ci
    cargo test --workspace --doc
    cargo doc --workspace --no-deps

# On a Mac it also lints what `shot` runs, which `--all-targets` leaves out (`test = false`).
# Format, spelling, workflows and lints. The pre-commit hook runs this.
[env("CARGO_BUILD_WARNINGS", "deny")]
lint: comments
    cargo fmt --all --check
    typos
    zizmor --offline .github
    cargo clippy --workspace --all-targets
    {{ if os() == "macos" { "cargo clippy -p viewer --test shots" } else { "" } }}

# Lines of Rust that hold a comment. It only goes down.
comment_budget := "8160"

# Fails when the Rust sources hold more comments than `comment_budget`, or fewer until it is lowered.
comments:
    @count=$(git grep --untracked -hE '(^|[[:space:]])//' -- '*.rs' | wc -l | tr -d ' '); \
    if [ "$count" -gt {{comment_budget}} ]; then \
        echo "$count comment lines, over the budget of {{comment_budget}}. Delete a comment that restates the code; turn one that states a constraint into a type, a name, an #[expect(.., reason = \"..\")] or a test." >&2; exit 1; \
    elif [ "$count" -lt {{comment_budget}} ]; then \
        echo "$count comment lines, under the budget of {{comment_budget}}: set comment_budget to $count in the justfile, so they stay gone." >&2; exit 1; \
    fi

# Explorer line coverage with uncovered lines listed; fails under 90%.
[env("CARGO_BUILD_WARNINGS", "deny")]
cov:
    cargo llvm-cov nextest -p explorer --fail-under-lines 90 --show-missing-lines

# Informational, not part of `check`.
# Line coverage report for viewer's non-UI logic (audio, commands, file_ops, mcp, metadata, pdf, persist, search, secret, update, video).
[env("CARGO_BUILD_WARNINGS", "deny")]
cov-viewer:
    cargo llvm-cov nextest -p viewer --lib --ignore-filename-regex 'crates[\\/]viewer[\\/]src[\\/]((app|assets|columns|context_menu|drag|explorer_panel|keys|launch|lib|main|menus|quick|row|stage|state|testing|theme|title_bar)(\.rs|[\\/])|commands[\\/](dispatch|palette|shortcuts_dialog)\.rs|mcp[\\/](bridge|dialog)\.rs|search[\\/]parity_bench\.rs|update[\\/]test_server\.rs|.*[\\/]tests(\.rs|[\\/].*))'

# Not part of `check`. Pass flags such as `-p explorer` or `--in-diff <file>`.
# Mutation testing over pure engine, mermaid, and non-UI viewer logic (`.cargo/mutants.toml`).
mutants *args:
    cargo mutants {{args}}

# Not part of `check`. Pass a filter such as `filter` to run one group, or set
# EXPLORER_SCAN_ROOT to a large folder (a brainstrike checkout) to bench real scans.
# Engine benchmarks against the design's budgets.
bench *args:
    cargo bench -p explorer --bench engine -- {{args}}

# The test `bench-models` runs. The test runner succeeds when a name matches
# nothing, so each recipe first checks that the test exists.
model_gate := "search::parity_bench::paired_bf16_vs_q8_benchmark_gate"

# Needs the model and media packs of both EmbeddingGemma 2 profiles in `store`.
# Benchmark Balanced (Q8) against Full (BF16): retrieval quality, latency, throughput, and worker RSS gate.
[unix]
bench-models store: fetch-llama
    #!/usr/bin/env bash
    set -euo pipefail
    bin="$(cargo test --release -p viewer --lib --no-run --message-format=json \
        | python3 -c 'import json,sys
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "viewer" and msg.get("profile", {}).get("test"):
            exe = msg.get("executable")
            if exe: print(exe)
    ' | tail -n1)"
    export STRIKEBRAIN_VIEWER_SEARCH_DIR="{{store}}"
    if ! "$bin" "{{model_gate}}" --exact --ignored --list | grep -Fx "{{model_gate}}: test" > /dev/null; then
        echo "No ignored test is named {{model_gate}}" >&2
        exit 1
    fi
    "$bin" "{{model_gate}}" --exact --ignored --nocapture

[windows]
[extension(".ps1")]
bench-models store: fetch-llama
    #!pwsh
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $true
    $env:STRIKEBRAIN_VIEWER_SEARCH_DIR = '{{store}}'
    $found = cargo test --release -p viewer --lib '{{model_gate}}' -- --exact --ignored --list
    if ($found -cnotcontains '{{model_gate}}: test') { throw 'No ignored test is named {{model_gate}}' }
    cargo test --release -p viewer --lib '{{model_gate}}' -- --exact --ignored --nocapture

# Unused dependencies or source files, then advisories, licenses, bans, sources.
deps:
    cargo shear --deny-warnings
    cargo deny check

# Apply rustfmt and Clippy's machine-applicable fixes.
fix:
    cargo clippy --fix --allow-dirty --allow-staged --workspace --all-targets
    cargo fmt --all

# Run the app.
run:
    cargo run -p viewer

# Render key states of the app offscreen (GPUI's Metal renderer, no window) to target/shots/*.png.
shot:
    cargo test -p viewer --test shots

# The builds take their icons from the pack: macOS its Assets.car and
# .icns, Windows its .ico, Linux its hicolor icons. Needs macOS 26 and
# Xcode 26 or later, resvg, ImageMagick and the Geist font.
# Rebuild brand/Strikebrain-Production-Pack, the icons and identity, from brand/build.sh.
[macos]
brand:
    brand/build.sh

# Fetch and SHA-256-verify pinned `llama-server` (`b13791`) into `target/llama/b13791/`.
[macos]
fetch-llama:
    #!/usr/bin/env bash
    set -euo pipefail
    out="target/llama/b13791"
    manifest="target/llama/b13791.sha256"
    if [ -f "$manifest" ] \
        && [ -x "$out/llama-server" ] \
        && [ -e "$out/libggml-metal.1.dylib" ] \
        && grep -q '  llama-server$' "$manifest" \
        && grep -q '  libggml-metal\.1\.dylib$' "$manifest" \
        && grep -q '  LICENSE$' "$manifest" \
        && (cd "$out" && shasum -a 256 -c ../b13791.sha256 > /dev/null 2>&1); then
        exit 0
    fi
    url="https://github.com/ggml-org/llama.cpp/releases/download/b13791/llama-b13791-bin-macos-arm64.tar.gz"
    sha="c9f4df19633a383999d9821a9293bfccdfee9f6465f95b92e5dd751756788621"
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    curl -fsSL "$url" -o "$work/llama.tgz"
    echo "$sha  $work/llama.tgz" | shasum -a 256 -c -
    tar -xzf "$work/llama.tgz" -C "$work"
    src="$work/llama-b13791"
    rm -rf "$out" "$manifest"
    mkdir -p "$out"
    cp -a \
        "$src/llama-server" \
        "$src/libllama-server-impl.dylib" \
        "$src"/libllama-common*.dylib \
        "$src"/libmtmd*.dylib \
        "$src/libllama.dylib" "$src"/libllama.1*.dylib \
        "$src"/libggml*.dylib \
        "$src/LICENSE" \
        "$out/"
    (cd "$out" && LC_ALL=C shasum -a 256 -- *) > "$work/b13791.sha256"
    mv "$work/b13791.sha256" "$manifest"

[linux]
fetch-llama:
    #!/usr/bin/env bash
    set -euo pipefail
    out="target/llama/b13791"
    manifest="target/llama/b13791.sha256"
    if [ -f "$manifest" ] \
        && [ -x "$out/llama-server" ] \
        && [ -e "$out/libggml-vulkan.so" ] \
        && grep -q '  llama-server$' "$manifest" \
        && grep -q '  libggml-vulkan\.so$' "$manifest" \
        && grep -q '  LICENSE$' "$manifest" \
        && (cd "$out" && sha256sum -c ../b13791.sha256 > /dev/null 2>&1); then
        exit 0
    fi
    url="https://github.com/ggml-org/llama.cpp/releases/download/b13791/llama-b13791-bin-ubuntu-vulkan-x64.tar.gz"
    sha="06ce554a55d7920ec8d408d67de4ab4691d44a8d8c75cc4f09cb32ea3cc3adfa"
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    curl -fsSL "$url" -o "$work/llama.tgz"
    echo "$sha  $work/llama.tgz" | sha256sum -c -
    tar -xzf "$work/llama.tgz" -C "$work"
    src="$work/llama-b13791"
    rm -rf "$out" "$manifest"
    mkdir -p "$out"
    cp -a \
        "$src/llama-server" \
        "$src/libllama-server-impl.so" \
        "$src"/libllama-common.so* \
        "$src"/libmtmd.so* \
        "$src/libllama.so" "$src"/libllama.so.* \
        "$src"/libggml*.so* \
        "$src/LICENSE" \
        "$out/"
    (cd "$out" && LC_ALL=C sha256sum -- *) > "$work/b13791.sha256"
    mv "$work/b13791.sha256" "$manifest"

[windows]
[extension(".ps1")]
fetch-llama:
    #!pwsh
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $true
    $out = Join-Path (Get-Location) 'target\llama\b13791'
    $manifest = Join-Path (Get-Location) 'target\llama\b13791.sha256'
    if ((Test-Path $manifest) -and (Test-Path (Join-Path $out 'llama-server.exe')) -and (Test-Path (Join-Path $out 'ggml-vulkan.dll'))) {
        $lines = Get-Content $manifest | Where-Object { $_.Trim() -ne '' }
        $valid = ($lines.Count -ge 4)
        $hasServer = $false
        $hasVulkan = $false
        foreach ($line in $lines) {
            if ($line -match '^([0-9a-f]{64})  (.+)$') {
                $expectedHash = $Matches[1]
                $relName = $Matches[2]
                if ($relName -eq 'llama-server.exe') { $hasServer = $true }
                if ($relName -eq 'ggml-vulkan.dll') { $hasVulkan = $true }
                $filePath = Join-Path $out $relName
                if (!(Test-Path $filePath) -or ((Get-FileHash -Algorithm SHA256 $filePath).Hash.ToLowerInvariant() -ne $expectedHash)) {
                    $valid = $false
                    break
                }
            } else {
                $valid = $false
                break
            }
        }
        if ($valid -and $hasServer -and $hasVulkan) { exit 0 }
    }
    $url = 'https://github.com/ggml-org/llama.cpp/releases/download/b13791/llama-b13791-bin-win-vulkan-x64.zip'
    $expected = '8b8e6a763365fbc0a1cbe3d782defa2e6dcc46b00cc744d49846df38b7ef238f'
    $work = Join-Path ([System.IO.Path]::GetTempPath()) ("llama-" + [System.Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force $work | Out-Null
    try {
        $zip = Join-Path $work 'llama.zip'
        Invoke-WebRequest -Uri $url -OutFile $zip
        $actual = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { throw "llama.cpp SHA-256 mismatch: got $actual, expected $expected" }
        Expand-Archive -Path $zip -DestinationPath $work -Force
        Remove-Item -Recurse -Force $out, $manifest -ErrorAction Ignore
        New-Item -ItemType Directory -Force $out | Out-Null
        $patterns = @(
            'llama-server.exe',
            'llama-server-impl.dll',
            'llama-common.dll',
            'mtmd.dll',
            'llama.dll',
            'ggml*.dll',
            'libomp.dll',
            'LICENSE*'
        )
        foreach ($pattern in $patterns) {
            Get-ChildItem -Path $work -Filter $pattern -File | Copy-Item -Destination $out
        }
        $sums = Get-ChildItem -Path $out -File | Sort-Object Name | ForEach-Object {
            "$((Get-FileHash -Algorithm SHA256 $_.FullName).Hash.ToLowerInvariant())  $($_.Name)"
        }
        $tmpManifest = Join-Path $work 'b13791.sha256'
        Set-Content -Path $tmpManifest -Value $sums -Encoding utf8NoBOM
        Move-Item -Path $tmpManifest -Destination $manifest -Force
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction Ignore
    }

# The Info.plist template lives in crates/viewer/bundle and the icon in the
# brand pack: Assets.car, which macOS 26 and later show with Liquid Glass
# and macOS 11 to 15 flattened, and an .icns beside it. The version comes
# from Cargo. Signed ad hoc, for this Mac only, unless
# CODESIGN_IDENTITY names a Developer ID Application certificate in the
# keychain. Developer ID builds sign with the hardened runtime and a secure
# timestamp, which notarization requires; ad-hoc builds omit the hardened
# runtime so macOS Library Validation does not reject bundled dylibs that
# have no Team ID.
# Build the macOS app: target/release/bundle/osx/Strikebrain Viewer.app.
[macos]
bundle: fetch-llama
    #!/usr/bin/env bash
    set -euo pipefail
    cargo auditable build --release --locked -p viewer
    version=$(cargo pkgid -p viewer | sed 's/.*[#@]//')
    app="target/release/bundle/osx/Strikebrain Viewer.app"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$app/Contents/Frameworks"
    cp target/release/strikebrain-viewer "$app/Contents/MacOS/"
    install -m755 target/llama/b13791/llama-server "$app/Contents/MacOS/llama-server"
    install_name_tool -add_rpath @loader_path/../Frameworks "$app/Contents/MacOS/llama-server"
    cp -a target/llama/b13791/*.dylib "$app/Contents/Frameworks/"
    cp LICENSE-MIT LICENSE-APACHE "$app/Contents/Resources/"
    cp target/llama/b13791/LICENSE "$app/Contents/Resources/LICENSE-llama.cpp"
    cp crates/viewer/bundle/LICENSE-pdf-resources "$app/Contents/Resources/"
    sed "s/@VERSION@/$version/g" crates/viewer/bundle/Info.plist > "$app/Contents/Info.plist"
    plutil -lint -s "$app/Contents/Info.plist"
    cp brand/Strikebrain-Production-Pack/platform/apple/{Assets.car,AppIcon.icns} "$app/Contents/Resources/"
    identity="${CODESIGN_IDENTITY:--}"
    # A secure timestamp and hardened runtime need a real Developer ID certificate
    # so every bundled dylib carries the same Team ID under Library Validation.
    sign_args=(--force -s "$identity")
    if [ "$identity" = "-" ]; then
        sign_args+=(--timestamp=none)
    else
        sign_args+=(--options runtime --timestamp)
    fi
    while IFS= read -r dylib; do
        codesign "${sign_args[@]}" "$dylib"
    done < <(find "$app/Contents/Frameworks" -type f -name '*.dylib' | sort)
    codesign "${sign_args[@]}" "$app/Contents/MacOS/llama-server"
    codesign "${sign_args[@]}" "$app"
    codesign --verify --deep --strict "$app"
    "$app/Contents/MacOS/llama-server" --version > /dev/null
    echo "$app ($version)"

# The image holds the app beside a link to /Applications, and is signed
# when CODESIGN_IDENTITY is set. When NOTARY_KEY also names an App Store
# Connect API key (.p8), with NOTARY_KEY_ID and NOTARY_ISSUER_ID, Apple
# notarizes the app and then the image, and each gets its ticket stapled:
# Gatekeeper then needs no network to open the app copied out of the image.
# Build the macOS disk image: target/release/bundle/Strikebrain-Viewer-<version>-macos-<arch>.dmg.
[macos]
dmg: bundle
    #!/usr/bin/env bash
    set -euo pipefail
    version=$(cargo pkgid -p viewer | sed 's/.*[#@]//')
    app="target/release/bundle/osx/Strikebrain Viewer.app"
    dmg="target/release/bundle/Strikebrain-Viewer-$version-macos-$(uname -m).dmg"
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    # Submits $1 and staples its ticket to $2. `--wait` returns once Apple
    # has an answer, whatever it is.
    notarize() {
        xcrun notarytool submit "$1" --key "$NOTARY_KEY" --key-id "$NOTARY_KEY_ID" \
            --issuer "$NOTARY_ISSUER_ID" --wait --output-format json > "$work/notary.json"
        cat "$work/notary.json"
        if ! jq -e '.status == "Accepted"' "$work/notary.json" > /dev/null; then
            xcrun notarytool log "$(jq -r .id "$work/notary.json")" --key "$NOTARY_KEY" \
                --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID"
            exit 1
        fi
        xcrun stapler staple "$2"
        xcrun stapler validate "$2"
    }
    if [ -n "${NOTARY_KEY:-}" ]; then
        [ -n "${CODESIGN_IDENTITY:-}" ] || { echo "notarizing needs CODESIGN_IDENTITY" >&2; exit 1; }
        # A zip can be notarized but not stapled; its ticket goes on the app.
        ditto -c -k --keepParent "$app" "$work/app.zip"
        notarize "$work/app.zip" "$app"
    fi
    mkdir "$work/root"
    cp -R "$app" "$work/root/"
    ln -s /Applications "$work/root/Applications"
    hdiutil create -volname "Strikebrain Viewer" -srcfolder "$work/root" -ov -format UDZO "$dmg" > /dev/null
    if [ -n "${CODESIGN_IDENTITY:-}" ]; then
        codesign --force --timestamp -s "$CODESIGN_IDENTITY" "$dmg"
    fi
    hdiutil verify -quiet "$dmg"
    if [ -n "${NOTARY_KEY:-}" ]; then
        notarize "$dmg" "$dmg"
    fi
    echo "$dmg"

# The .tar.gz is laid out as a prefix (bin/, lib/, share/), to unpack into
# ~/.local or /usr/local; the .deb's dependencies are read from the binary.
# The icons are the brand pack's hicolor set. Needs dpkg-dev.
# Build the Linux packages, a .tar.gz and a .deb, in target/release/bundle.
[linux]
linux-packages: fetch-llama
    #!/usr/bin/env bash
    set -euo pipefail
    cargo auditable build --release --locked -p viewer
    version=$(cargo pkgid -p viewer | sed 's/.*[#@]//')
    out=target/release/bundle
    id=ai.brainstrike.viewer
    stage() {
        install -Dm755 target/release/strikebrain-viewer "$1/bin/strikebrain-viewer"
        mkdir -p "$1/lib/strikebrain-viewer/llama"
        cp -a target/llama/b13791/. "$1/lib/strikebrain-viewer/llama/"
        install -Dm644 "crates/viewer/bundle/$id.desktop" "$1/share/applications/$id.desktop"
        mkdir -p "$1/share/icons"
        cp -R brand/Strikebrain-Production-Pack/platform/linux/hicolor "$1/share/icons/"
        install -Dm644 LICENSE-MIT LICENSE-APACHE crates/viewer/bundle/LICENSE-pdf-resources -t "$1/share/doc/strikebrain-viewer"
        install -Dm644 target/llama/b13791/LICENSE "$1/share/doc/strikebrain-viewer/LICENSE-llama.cpp"
    }
    name="strikebrain-viewer-$version-linux-$(uname -m)"
    rm -rf "$out/$name" "$out/deb"
    stage "$out/$name"
    tar -czf "$out/$name.tar.gz" -C "$out" "$name"
    arch=$(dpkg --print-architecture)
    stage "$out/deb/usr"
    mkdir -p "$out/deb/DEBIAN"
    # dpkg-shlibdeps reads the libraries the binary links and names their
    # packages; it wants a source tree's debian/control beside it. The
    # Wayland client library and the Vulkan loader are opened at run time,
    # so they are named by hand.
    depends=$(cd "$out" && mkdir -p debian && touch debian/control \
        && mapfile -t libs < <(find deb/usr/lib/strikebrain-viewer/llama -maxdepth 1 -type f -name '*.so*' | sort) \
        && dpkg-shlibdeps -ldeb/usr/lib/strikebrain-viewer/llama -O \
            deb/usr/bin/strikebrain-viewer \
            deb/usr/lib/strikebrain-viewer/llama/llama-server \
            "${libs[@]}" \
        | sed 's/^shlibs:Depends=//')
    rm -r "$out/debian"
    cat > "$out/deb/DEBIAN/control" <<CONTROL
    Package: strikebrain-viewer
    Version: $version
    Section: utils
    Priority: optional
    Architecture: $arch
    Depends: $depends, libwayland-client0, libvulkan1
    Maintainer: Sean Dearnaley <seandearnaley@users.noreply.github.com>
    Homepage: https://github.com/seandearnaley/strikebrain-viewer
    Description: A viewer for folders of text, images, audio and video
     A file tree on the left, where you filter and check files, and a stage
     on the right that shows them one at a time or as a gallery.
    CONTROL
    deb="$out/strikebrain-viewer_${version}_$arch.deb"
    dpkg-deb --root-owner-group --build "$out/deb" "$deb" > /dev/null
    rm -r "$out/deb" "$out/$name"
    dpkg-deb --info "$deb"
    dpkg-deb --contents "$deb"
    echo "$out/$name.tar.gz"
    echo "$deb"

# The .zip holds the executable, llama-server runtime and the licenses; the installer, made with
# Inno Setup 6 from crates/viewer/bundle/windows.iss, puts them in the
# user's Programs folder with a Start menu entry. Unsigned unless SIGNTOOL
# holds a whole signing command, to which the file is added; the release
# workflow sets it to run crates/viewer/bundle/windows-sign.ps1. Inno Setup
# then signs the executable (unless it is signed already), the uninstaller
# and the installer with it, and the .zip, made afterwards, holds the signed
# executable.
# Build the Windows packages, a .zip and an installer, in target\release\bundle.
[windows]
[extension(".ps1")]
windows-packages: fetch-llama
    #!pwsh
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $true
    cargo auditable build --release --locked -p viewer
    $version = (cargo pkgid -p viewer) -replace '.*[#@]'
    $out = Join-Path (Get-Location) 'target\release\bundle'
    $name = "strikebrain-viewer-$version-windows-x64"
    $stage = Join-Path $out $name
    Remove-Item -Recurse -Force $stage -ErrorAction Ignore
    New-Item -ItemType Directory -Force $stage | Out-Null
    Copy-Item target\release\strikebrain-viewer.exe, LICENSE-MIT, LICENSE-APACHE, crates\viewer\bundle\LICENSE-pdf-resources $stage
    $llama = if ($env:LLAMA_DIR) { $env:LLAMA_DIR } else { 'target\llama\b13791' }
    Copy-Item -Recurse $llama (Join-Path $stage 'llama')
    $sign = @()
    if ($env:SIGNTOOL) {
        # Inno Setup writes a quote in a sign tool's command as $q, and the
        # file to sign as $f.
        $sign = '/DSign', "/Ssign=$($env:SIGNTOOL.Replace('"', '$q')) `$f"
    }
    $iscc = (Get-Command iscc -ErrorAction Ignore)?.Source ?? "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    & $iscc /Qp "/DVersion=$version" "/DStage=$stage" "/O$out" @sign crates\viewer\bundle\windows.iss
    Compress-Archive -Path $stage -DestinationPath "$out\$name.zip" -Force
    Remove-Item -Recurse -Force $stage
    Get-ChildItem "$out\*windows-x64*" | ForEach-Object { $_.FullName }

# Install the pinned tools and the pre-commit hook. Needs cargo-binstall.
setup:
    cargo binstall --no-confirm --locked just@1.60.0 typos-cli@1.53.0 cargo-nextest@0.9.154 cargo-llvm-cov@0.9.4 cargo-deny@0.22.3 cargo-shear@1.14.1 cargo-auditable@0.7.8 zizmor@1.33.1 cargo-mutants@27.1.0 bacon@3.27.0
    git config core.hooksPath .githooks
