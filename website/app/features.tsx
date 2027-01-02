import { chapters, timestamp } from "../lib/chapters.ts";
import { guide } from "../lib/downloads.ts";
import { media } from "../lib/media.ts";
import { Capture } from "./capture.tsx";
import { Finder } from "./finder.tsx";
import { Icon } from "./glyph.tsx";

const Watch = ({ chapter }: { chapter: number }) => {
  const { start } = chapters[chapter];
  return (
    <a
      className="watch"
      href={media(`tour.mp4#t=${start}`)}
      data-time={start}
      aria-haspopup="dialog"
    >
      <Icon name="play" />
      Watch the tour from {timestamp(start)}
    </a>
  );
};

export const Search = () => (
  <section className="wrap" id="search" aria-labelledby="search-title">
    <div className="head">
      <h2 id="search-title">Find it by memory.</h2>
      <div>
        <p>
          Remember the orange jacket but not the filename? Describe it. An
          optional model indexes what is in your photos, sound, video and text,
          and it runs on your computer.
        </p>
        <Watch chapter={3} />
      </div>
    </div>
    <Finder />
    <div className="pair">
      <article>
        <Capture name="similar" />
        <h3>Start from a file</h3>
        <p>
          Find Similar takes a photo, a crop of it or a loop of sound as the
          query. Here it turns up a copy in another folder, then the same hiker
          from closer up.
        </p>
        <Watch chapter={4} />
      </article>
      <article>
        <Capture name="atlas" />
        <h3>See the folder as a map</h3>
        <p>
          Atlas places files by what they mean. Related photos sit together,
          whatever they are called and wherever they are kept.
        </p>
        <Watch chapter={5} />
      </article>
    </div>
  </section>
);

const abilities = [
  [
    "Command Palette",
    "Every command in one list, each with its key. Press F1, or ⇧⌘P on a Mac.",
  ],
  [
    "Your own shortcuts",
    "Record a new key for any command, two-key chords included. Conflicts show up as you record.",
  ],
  [
    "Local agents",
    "An MCP server lets an AI agent search your indexes, drive the window or organize files. It is off until you turn it on.",
  ],
  [
    "Live Text",
    "Select and copy the words in a picture, on macOS and Windows.",
  ],
  [
    "Inspector",
    "Camera, lens and exposure, codec and sample rate, and the prompt saved in a generated image.",
  ],
  [
    "Undo",
    "Move to Trash can be undone. The app never edits what is inside your files.",
  ],
] as const;

export const Features = () => (
  <section className="wrap" id="features" aria-labelledby="features-title">
    <div className="head">
      <h2 id="features-title">Look closer, then tidy up.</h2>
      <p>
        Check the details across takes, see where the space went, and clear out
        the copies you don’t need.
      </p>
    </div>
    <article className="lead">
      <Capture name="compare" />
      <div>
        <h3>Compare two to four files</h3>
        <p>
          Zoom or pan one photo and the others follow. With audio, switch
          between takes.
        </p>
        <Watch chapter={6} />
      </div>
    </article>
    <article className="lead">
      <Capture name="storage" />
      <div>
        <h3>See what takes up the space</h3>
        <p>
          A treemap, pie or bar chart covers the whole folder, hidden files
          included. With an index, Duplicates puts near-identical files side by
          side so you can remove the spare.
        </p>
        <Watch chapter={7} />
      </div>
    </article>
    <div className="keyboard">
      <div>
        <h2>Run it from the keyboard.</h2>
        <Capture name="palette" />
      </div>
      <dl>
        {abilities.map(([name, text]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>{text}</dd>
          </div>
        ))}
      </dl>
    </div>
  </section>
);

const formats = [
  [
    "Images",
    "PNG, JPEG, HEIC, AVIF, WebP, GIF, TIFF, BMP, ICO, SVG",
    "Camera RAW files show their preview: ARW, CR2, CR3, DNG, NEF, ORF, PEF, RAF, RW2",
  ],
  [
    "Audio",
    "WAV, AIFF, FLAC, MP3, Ogg Vorbis, Ogg Opus, M4A",
    "Files up to 256 MiB",
  ],
  [
    "Video",
    "MP4, MOV, MKV, WebM, M4V",
    "H.264 and MJPEG are built in. HEVC, VP9 and AV1 need ffmpeg",
  ],
  [
    "Documents",
    "PDF, Markdown, Mermaid",
    "PDFs can’t be searched or filled in yet, and password-protected ones don’t open",
  ],
  [
    "Tables and code",
    "CSV, TSV and source code",
    "Tables switch to the original text",
  ],
] as const;

export const Formats = () => (
  <section className="wrap" id="formats" aria-labelledby="formats-title">
    <div className="head">
      <h2 id="formats-title">What it opens</h2>
      <p>
        The <a href={`${guide}#file-formats`}>guide</a> has every format and
        limit.
      </p>
    </div>
    <table className="formats">
      <thead>
        <tr>
          <th scope="col">Kind</th>
          <th scope="col">Formats</th>
          <th scope="col">Worth knowing</th>
        </tr>
      </thead>
      <tbody>
        {formats.map(([kind, types, limits]) => (
          <tr key={kind}>
            <th scope="row">{kind}</th>
            <td>{types}</td>
            <td>{limits}</td>
          </tr>
        ))}
      </tbody>
    </table>
  </section>
);
