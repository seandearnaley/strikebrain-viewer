import { guide, packages, repository } from "../lib/downloads.ts";
import { Icon } from "./glyph.tsx";

export const Downloads = ({ version }: { version: string }) => {
  const files = packages(version);
  return (
    <section className="band" id="download" aria-labelledby="download-title">
      <div className="wrap">
        <div className="head">
          <h2 id="download-title">Your files stay on your computer.</h2>
          <p>
            There is no account and no telemetry. The app goes online to check
            for updates, which you can turn off, and to fetch a search model if
            you ask for one.
          </p>
        </div>
        <div className="systems">
          <div>
            <h3>macOS</h3>
            <p>Apple silicon</p>
            <a
              className="button"
              href={files.mac}
              aria-label="Download DMG for macOS, Apple silicon"
            >
              <Icon name="apple" />
              Download DMG
            </a>
            <p className="other">
              With Homebrew:
              <code>
                brew install --cask seandearnaley/tap/
                <wbr />
                strikebrain-viewer
              </code>
            </p>
          </div>
          <div>
            <h3>Windows</h3>
            <p>x64</p>
            <a
              className="button"
              href={files.windows}
              aria-label="Download installer for Windows, x64"
            >
              <Icon name="windows" />
              Download installer
            </a>
            <p className="other">
              Without installing: <a href={files.zip}>portable ZIP</a>
            </p>
          </div>
          <div>
            <h3>Linux</h3>
            <p>Debian and Ubuntu, x86-64</p>
            <a
              className="button"
              href={files.linux}
              aria-label="Download DEB for Debian or Ubuntu Linux, x86-64"
            >
              <Icon name="linux" />
              Download DEB
            </a>
            <p className="other">
              Other distributions: <a href={files.tar}>TAR.GZ</a>
            </p>
          </div>
        </div>
        <p className="note">
          <a href={`${repository}/releases/tag/v${version}`}>
            Version {version}
          </a>{" "}
          is free and open source, under the MIT or Apache 2.0 license.{" "}
          <a href={files.sums}>Checksums</a>,{" "}
          <a href={`${repository}/releases/latest`}>latest release</a> and{" "}
          <a href={`${guide}#updates`}>how updates work</a>.
        </p>
      </div>
    </section>
  );
};
