import { media } from "../lib/media.ts";
import { Dialogs } from "./dialogs.tsx";
import { Downloads } from "./downloads.tsx";
import { Features, Formats, Search } from "./features.tsx";
import { Footer } from "./footer.tsx";
import { Icon } from "./glyph.tsx";
import { Header } from "./header.tsx";
import { Speed } from "./speed.tsx";
import { Viewer } from "./viewer.tsx";

export const Home = ({ version }: { version: string }) => (
  <>
    <a className="skip" href="#main">
      Skip to content
    </a>
    <Header />
    <main id="main">
      <section className="hero wrap" aria-labelledby="title">
        <div className="head">
          <h1 id="title">Open the whole folder.</h1>
          <div>
            <p>
              Photos, sound, video, PDFs, notes, tables and code, side by side
              in one fast native window. Free for macOS, Windows and Linux.
            </p>
            <div className="actions">
              <a className="button" href="#download">
                <Icon name="download-icon" />
                Download
              </a>
              <a
                className="button quiet"
                href={media("tour.mp4")}
                data-time="0"
                aria-haspopup="dialog"
              >
                <Icon name="play" />
                Watch the tour <span>1:12</span>
              </a>
            </div>
          </div>
        </div>
        <Viewer />
        <p className="caption">
          These are captures of the app. Choose a file, or step through the
          folder with the arrow keys. To try it in the app,{" "}
          <a className="sample" href={media("Expedition.zip")} download>
            download this folder (ZIP, 5.5 MB)
          </a>
          .
        </p>
      </section>
      <Search />
      <Speed />
      <Features />
      <Formats />
      <Downloads version={version} />
    </main>
    <Footer />
    <Dialogs />
  </>
);
