import Link from "next/link";

import { chapters, timestamp } from "../lib/chapters.ts";
import { repository } from "../lib/downloads.ts";
import { media } from "../lib/media.ts";
import { Icon } from "./glyph.tsx";

const descriptions = [
  <>
    <div>
      <p>
        Open a file from your desktop in a compact QuickView window. Space or
        Esc closes it. Enter opens the full workspace. Viewer opens a single
        file without scanning the rest of its folder.
      </p>
      <p>
        Drop in folders to see thumbnails, first pages, waveforms and video
        strips together. Switch to List, sort by size or filter by kind. Add a
        minus sign to exclude a word. Viewer follows changes in open folders.
      </p>
      <p>
        Step through files with the arrow keys, mark picks with X and go back
        through your history. Press Space on an image to present it on black.
        Choose light, dark or system appearance.
      </p>
      <p>
        Rust and GPUI draw visible rows and tiles on the GPU as you scroll. The
        project’s <a href={`${repository}#performance`}>benchmarks</a> cover a
        million-entry tree and a gallery of 100,000 files.
      </p>
    </div>
    <a className="screen" href={media("mixed.webp")}>
      <picture>
        <img
          src="/media/mixed.webp"
          loading="lazy"
          width="2120"
          height="908"
          alt="Expedition gallery with thumbnails for a sound recording, a video and photographs."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Hover over a waveform to listen, or open the file to seek and loop. See
        tempo, key and loop markers when the file carries them. Switch between
        takes in Compare. Play WAV, AIFF, FLAC, MP3, Ogg, Opus and M4A.
      </p>
      <p>
        Skim a video’s frame strip, play it with sound at up to 4K and press L
        to loop. H.264 and MJPEG decoding is built in. Other codecs such as
        HEVC, VP9 and AV1 can use <code>ffmpeg</code> and <code>ffprobe</code>{" "}
        on your system. Audio files can be up to 256 MiB and videos up to 4 GiB.
      </p>
    </div>
    <a className="screen" href={media("scrub9.webp")}>
      <picture>
        <img
          src="/media/scrub9.webp"
          loading="lazy"
          width="2120"
          height="1200"
          alt="Crossing.mp4 paused near the end of the timeline on an orange tent under the stars."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Follow page links in PDFs, read formatted Markdown with local images, or
        open a syntax-highlighted source file. Mermaid diagrams render in Rust,
        inline or standalone. Switch to source, copy it or expand the diagram to
        zoom.
      </p>
      <p>
        View CSV and TSV as tables with fixed headers. Press ⌘F or Ctrl+F to
        find a value, copy the selected cell or press T to see the original
        text. PDFs support viewing and links, with no text search, text
        selection, forms or password unlock.
      </p>
    </div>
    <a className="screen" href={media("notes.webp")}>
      <picture>
        <img
          src="/media/notes.webp"
          loading="lazy"
          width="2120"
          height="1200"
          alt="Field notes rendered as Markdown with a Mermaid route diagram."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Press ⌘K on macOS or Ctrl+K on Windows and Linux. Search names, paths,
        full text, tags and saved image prompts without a model. Narrow by kind
        or folder, sort by relevance, date or size, and switch between a grid
        and a list.
      </p>
      <p>
        For semantic search, choose Download Model in Viewer. EmbeddingGemma 2
        runs locally. Balanced (Q8) uses 295.5 MB for text and 529.1 MB for the
        optional media encoder. Compact (Q4) and Full (BF16) are also available.
      </p>
      <p>
        In Index Settings choose which files to index per folder, pause or
        resume work and review issues. Hybrid search combines direct matches
        with the model’s results. Pin a search as a live Smart View. The{" "}
        <code>search</code> command queries existing indexes and prints JSON.
      </p>
    </div>
    <a className="screen" href={media("model.webp")}>
      <picture>
        <img
          src="/media/model.webp"
          loading="lazy"
          width="2120"
          height="1200"
          alt="Index Settings with the installed Balanced Q8 model and media encoder and automatic indexing enabled."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        With a local model and an indexed folder, open Related to see a file’s
        nearest neighbors by kind. Paste a picture into Search or run Find
        Similar on an image, sound or video. Narrow the query to a crop or an
        audio loop.
      </p>
      <p>
        Add words or mark examples with More like this and Less like this. Save
        the combination as a Concept in the sidebar to revisit it as your
        library grows.
      </p>
    </div>
    <a className="screen" href={media("related.webp")}>
      <picture>
        <img
          src="/media/related.webp"
          loading="lazy"
          width="2120"
          height="908"
          alt="The Related rail groups the closest images beside DSC_0028.jpg."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Open Atlas with ⌘4 or Ctrl+4. The local model places related files near
        one another. Pan, zoom and pick a point to preview it. Use Lasso to open
        a group as a gallery, or name your own axes in Compass.
      </p>
      <p>
        Follow links between different kinds of media, trace a path between two
        files for a storyboard or explore changes over time with Timeline.
      </p>
    </div>
    <a className="screen" href={media("pin.webp")}>
      <picture>
        <img
          src="/media/pin.webp"
          loading="lazy"
          width="2120"
          height="908"
          alt="Dusk.jpg selected on Atlas, with a larger preview in the inspector."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Check two to four files and choose Compare Selected. Zoom and pan images
        together, or switch between recordings. Browse JPEG, PNG, HEIC, AVIF,
        WebP, GIF, TIFF and SVG, plus embedded JPEG previews in supported camera
        RAW files.
      </p>
      <p>
        Open Inspector for dimensions, camera, lens, exposure, audio sample
        rate, video codec, tags or generation prompts when available.
      </p>
    </div>
    <a className="screen" href={media("inspector.webp")}>
      <picture>
        <img
          src="/media/inspector.webp"
          loading="lazy"
          width="2120"
          height="1200"
          alt="Inspector showing dimensions, color depth, file size and location."
        />
      </picture>
    </a>
  </>,
  <>
    <div>
      <p>
        Storage counts hidden and ignored files, including .git. Compare logical
        and allocated sizes, explore a treemap, pie or bar chart and sort by
        extension or largest file. An index adds topics, near-duplicate review
        and comparisons between folders.
      </p>
      <p>
        Cut, copy, paste, create folders, rename or drag files into place. Move
        to… can suggest destinations by similarity. Move to Trash supports Undo.
        If the volume has no Trash, Viewer asks before deleting permanently.
      </p>
      <p>
        Viewer leaves file contents intact and writes no sidecars into your
        folders. Removing a top-level folder from the sidebar leaves it on disk.
      </p>
    </div>
    <a className="screen" href={media("storage.webp")}>
      <picture>
        <img
          src="/media/storage.webp"
          loading="lazy"
          width="2120"
          height="1200"
          alt="Storage measures the Expedition folder and shows a treemap and a size breakdown."
        />
      </picture>
    </a>
  </>,
];
export const Features = () => (
  <section
    id="features"
    className="features wrap"
    aria-labelledby="feature-title"
  >
    <h2 id="feature-title">Inside the viewer</h2>
    <p>
      Use the same tools across desktops. Most shortcuts use ⌘ on macOS and Ctrl
      on Windows and Linux.
    </p>
    <div className="chapters">
      {chapters.map(({ title, start, summary }, index) => (
        <article key={start}>
          <details>
            <summary>
              <span>{String(index + 1).padStart(2, "0")}</span>
              <strong>{title}</strong>
              <span>{summary}</span>
            </summary>
            <div className="body">{descriptions[index]}</div>
          </details>
          <a
            className="time"
            data-time={start}
            href={`/media/tour.mp4#t=${start}`}
            aria-label={`Play ${title} at ${timestamp(start)}`}
          >
            <Icon name="play" />
            {timestamp(start)}
          </a>
        </article>
      ))}
    </div>
    <div className="more">
      <Link href="/tour">
        Read the tour <Icon name="arrow-right" />
      </Link>
      <a href="https://github.com/seandearnaley/strikebrain-viewer/blob/main/docs/GUIDE.md#keys">
        All shortcuts <Icon name="arrow-up-right" />
      </a>
    </div>
  </section>
);
