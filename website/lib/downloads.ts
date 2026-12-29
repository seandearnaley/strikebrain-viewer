export const repository = "https://github.com/seandearnaley/strikebrain-viewer";
export const guide = `${repository}/blob/main/docs/GUIDE.md`;
export const fallbackVersion = "0.18.0";

export const packages = (version: string) => {
  const base = `${repository}/releases/download/v${version}`;
  return {
    mac: `${base}/Strikebrain-Viewer-${version}-macos-arm64.dmg`,
    windows: `${base}/Strikebrain-Viewer-${version}-windows-x64-setup.exe`,
    zip: `${base}/strikebrain-viewer-${version}-windows-x64.zip`,
    linux: `${base}/strikebrain-viewer_${version}_amd64.deb`,
    tar: `${base}/strikebrain-viewer-${version}-linux-x86_64.tar.gz`,
    sums: `${base}/SHA256SUMS`,
  };
};
