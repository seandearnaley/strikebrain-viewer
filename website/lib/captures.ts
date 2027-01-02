// Viewer 0.20.2 photographed offscreen; ARTWORK.md says how. Each capture comes in both of the app's
// themes as `/media/app/<name>-<wide|slim>-<light|dark>.webp`. One with no slim size has only the wide.
type Size = readonly [width: number, height: number];
interface Capture {
  alt: string;
  moving?: boolean;
  wide?: Size;
  slim?: Size | null;
}

export const narrow = "(max-width: 700px)";
export const dark = "(prefers-color-scheme: dark)";

export const captures = {
  folder: {
    alt: "The Expedition folder as a gallery: photos, a waveform, a video, a PDF and a note in one grid.",
  },
  sound: {
    alt: "Alpine wind.wav playing, with the playhead crossing its waveform.",
    moving: true,
  },
  video: {
    alt: "Crossing.mp4 playing, from a forest road to a mountain at sunset.",
    moving: true,
  },
  photo: {
    alt: "DSC_0028.jpg, a hiker in an orange jacket above the clouds, filling the window.",
  },
  pdf: {
    alt: "Field guide.pdf open at its first page, titled The approach.",
  },
  notes: {
    alt: "Field notes.md as formatted Markdown, with a Mermaid flowchart of the route.",
  },
  table: {
    alt: "Route.csv as a table of five stops with elevations, arrival times and temperatures.",
  },
  code: {
    alt: "Trail.rs with its Rust syntax highlighted.",
  },
  hiker: {
    alt: "“hiker in orange” typed into Search. The first three results are photos of the hiker.",
    moving: true,
  },
  tent: {
    alt: "“tent under the stars” typed into Search. The first result is Basecamp.jpg, a lit tent at night.",
    moving: true,
  },
  road: {
    alt: "“winding forest road” typed into Search. The first results are Hairpins.jpg and the video Crossing.mp4.",
    moving: true,
  },
  similar: {
    alt: "Files similar to DSC_0028.jpg: a copy named Final.jpg, another photo of the hiker, then more mountains.",
  },
  atlas: {
    alt: "Atlas zoomed in on a cluster of overlapping landscape photos, with a waveform beside them.",
    wide: [860, 748],
    slim: null,
  },
  compare: {
    alt: "Two photos of the hiker side by side in Compare, with Sync on.",
  },
  storage: {
    alt: "A treemap of the Expedition folder beside a list of its largest files.",
    wide: [2000, 760],
    slim: [860, 590],
  },
  palette: {
    alt: "The Command Palette open over a photo, listing commands and their keys.",
  },
} satisfies Record<string, Capture>;

export type CaptureName = keyof typeof captures;

export const capture = (name: CaptureName): Required<Capture> => ({
  moving: false,
  wide: [2000, 1240],
  slim: [860, 1120],
  ...captures[name],
});

export const source = (
  name: CaptureName,
  width: "wide" | "slim",
  theme: "light" | "dark",
  still = false
) => `/media/app/${name}-${width}-${theme}${still ? "-still" : ""}.webp`;
