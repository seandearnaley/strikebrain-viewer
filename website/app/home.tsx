import { media } from "../lib/media.ts";
import { Dialogs } from "./dialogs.tsx";
import { Downloads } from "./downloads.tsx";
import { Features } from "./features.tsx";
import { Examples, Showcase } from "./gallery.tsx";
import { Icon } from "./glyph.tsx";
import { Header } from "./header.tsx";

export const Home = ({ version }: { version: string }) => (
  <>
    <a className="skip" href="#main">
      Skip to content
    </a>
    <Header />
    <main id="main">
      <section className="hero" aria-labelledby="title">
        <div className="intro">
          <canvas className="field" aria-hidden="true" />
          <h1 id="title">
            All your files. <span>One viewer.</span>
          </h1>
          <p>
            A fast, native Rust viewer for images, audio, video, code and
            documents. <span>Built for macOS, Windows and Linux.</span>
          </p>
          <div className="actions">
            <a className="button" href="#download">
              <Icon name="download-icon" />
              Download
            </a>
            <a
              className="button glass"
              href={media("tour.mp4")}
              data-time="0"
              aria-haspopup="dialog"
            >
              <Icon name="play" />
              Watch tour <span>1:12</span>
            </a>
          </div>
        </div>
        <Showcase />
      </section>
      <Examples />
      <Features />
      <Downloads version={version} />
    </main>
    <footer className="wrap">
      <a className="brand" href="#top">
        <picture>
          <img width="36" height="36" src="/media/mark.svg" alt="" />
        </picture>
        Strikebrain Viewer
      </a>
      <nav aria-label="Footer">
        <a href="#features">Features</a>
        <a href="#embeddings">Embeddings</a>
        <a href="https://github.com/seandearnaley/strikebrain-viewer/blob/main/docs/GUIDE.md">
          Guide <Icon name="arrow-up-right" external />
        </a>
        <a href="https://github.com/seandearnaley/strikebrain-viewer">
          GitHub <Icon name="arrow-up-right" external />
        </a>
      </nav>
    </footer>
    <Dialogs />
  </>
);
