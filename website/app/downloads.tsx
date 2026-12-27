import { guide, packages, repository } from "../lib/downloads.ts";
import { Icon } from "./glyph.tsx";

export const Downloads = ({ version }: { version: string }) => {
  const files = packages(version);
  return (
    <section
      className="download"
      id="download"
      aria-labelledby="download-title"
    >
      <canvas className="field" aria-hidden="true" />
      <h2 id="download-title">Download Strikebrain Viewer</h2>
      <p>
        Free and open source ·{" "}
        <a href={`${repository}/releases/tag/v${version}`}>Version {version}</a>
      </p>
      <div className="systems">
        <div>
          <a
            className="button"
            href={files.mac}
            aria-label="Download for macOS, Apple silicon, DMG"
          >
            <Icon name="apple" />
            macOS
            <Icon name="arrow-down" />
          </a>
          <p>Apple silicon · DMG</p>
          <a href={`${guide}#install`}>Homebrew instructions</a>
        </div>
        <div>
          <a
            className="button"
            href={files.windows}
            aria-label="Download for Windows, x64 installer"
          >
            <Icon name="windows" />
            Windows
            <Icon name="arrow-down" />
          </a>
          <p>x64 · Installer</p> <a href={files.zip}>Portable ZIP</a>
        </div>
        <div>
          <a
            className="button"
            href={files.linux}
            aria-label="Download for Linux, Debian or Ubuntu, x86-64, DEB"
          >
            <Icon name="linux" />
            Linux
            <Icon name="arrow-down" />
          </a>
          <p>Debian / Ubuntu · x86-64 DEB</p>
          <a href={files.tar}>Other Linux · TAR.GZ</a>
        </div>
      </div>
      <div className="info">
        <p>
          No account or telemetry. Open a folder and browse offline. Automatic
          update checks can be turned off.
        </p>
        <a href={files.sums}>Checksums</a>
        <a href={`${repository}/releases/latest`}>Latest release</a>
        <a href={`${guide}#updates`}>Updates</a>
      </div>
    </section>
  );
};
