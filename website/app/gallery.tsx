"use client";
import { useState } from "react";
import type { KeyboardEvent } from "react";

import { media } from "../lib/media.ts";
import { Icon } from "./glyph.tsx";

const descriptions = {
  stage:
    "Strikebrain Viewer showing DSC_0028.jpg, a hiker in an orange jacket above the clouds, with the Expedition file tree on the left.",
  mixed:
    "Gallery shows photographs, a waveform and video frames from Expedition in one grid.",
  audio31: "A playhead crosses the stereo waveform of Alpine wind.wav.",
  compare:
    "Compare shows two photos of the hiker side by side with synchronized zoom.",
  images:
    "Search for “hiker in orange” with Images selected. The first results include DSC_0027.jpg and DSC_0028.jpg.",
  similar:
    "Find Similar starts with DSC_0028.jpg and returns Final.jpg and DSC_0027.jpg.",
  pin: "Dusk.jpg is selected on Atlas, with nearby photos and a larger preview in the inspector.",
};
type View = keyof typeof descriptions;
const previews = [
  ["stage", "image", "Image"],
  ["mixed", "images", "Gallery"],
  ["audio31", "audio-lines", "Audio"],
  ["compare", "columns-2", "Compare"],
  ["images", "search", "Search"],
  ["pin", "map", "Atlas"],
] as const;
const examples = [
  ["images", "message-circle", "Describe a scene"],
  ["similar", "scan-search", "Find Similar"],
  ["pin", "map", "Explore Atlas"],
] as const;
const captions = {
  images:
    "“Hiker in orange” finds DSC_0027.jpg and DSC_0028.jpg. Neither filename contains a word from the query.",
  similar:
    "Start with DSC_0028.jpg. Find Similar turns up a copy tucked away in Prints and another view of the same hiker.",
  pin: "Zoom in on a cluster of mountain photos. Select Dusk.jpg to inspect it without losing your place on the map.",
};
const move = (event: KeyboardEvent<HTMLButtonElement>, index: number) => {
  const deltas: Record<string, number> = {
    ArrowLeft: -1,
    ArrowUp: -1,
    ArrowRight: 1,
    ArrowDown: 1,
  };
  const delta = deltas[event.key];
  if (!delta) {
    return;
  }
  event.preventDefault();
  const group = event.currentTarget.parentElement?.querySelectorAll("button");
  if (!group) {
    return;
  }
  const target = group[(index + delta + group.length) % group.length];
  target.focus();
  target.click();
};
const Screen = ({ view, hero = false }: { view: View; hero?: boolean }) => {
  const src = `/media/${view}.webp`;
  const cover = view === "stage";
  return (
    <a
      className="screen"
      href={src}
      aria-haspopup="dialog"
      aria-label={`Enlarge ${descriptions[view]}`}
    >
      <picture>
        <img
          key={view}
          src={src}
          srcSet={
            cover
              ? "/media/stage-small.webp 1060w, /media/stage.webp 2120w"
              : undefined
          }
          sizes={
            cover
              ? "(max-width: 800px) 96vw, (max-width: 1400px) 82vw, 1140px"
              : undefined
          }
          alt={descriptions[view]}
          width={2120}
          height={908}
          loading={hero ? "eager" : "lazy"}
          fetchPriority={cover ? "high" : undefined}
        />
      </picture>
    </a>
  );
};
export const Showcase = () => {
  const [view, setView] = useState<View>("stage");
  return (
    <div className="showcase" data-gallery="">
      <Screen view={view} hero />
      <fieldset className="modes" aria-label="App previews">
        {previews.map(([key, icon, label], index) => (
          <button
            type="button"
            key={key}
            data-view={key}
            aria-pressed={view === key}
            onClick={() => {
              setView(key);
            }}
            onKeyDown={(event) => {
              move(event, index);
            }}
          >
            <Icon name={icon} />
            {label}
          </button>
        ))}
      </fieldset>
    </div>
  );
};
export const Examples = () => {
  const [view, setView] = useState<keyof typeof captions>("images");
  return (
    <section
      id="embeddings"
      className="discovery wrap"
      data-gallery=""
      aria-labelledby="discovery-title"
    >
      <div className="copy">
        <h2 id="discovery-title">Find it by memory.</h2>
        <p>
          Remember the orange jacket but forgot the filename? The optional model
          turns words, images, sounds and video into embeddings, so you can
          search by meaning. It all runs on your computer.
        </p>
        <fieldset className="choices" aria-label="Explore the embedding engine">
          {examples.map(([key, icon, label], index) => (
            <button
              type="button"
              key={key}
              data-view={key}
              aria-pressed={view === key}
              onClick={() => {
                setView(key);
              }}
              onKeyDown={(event) => {
                move(event, index);
              }}
            >
              <Icon name={icon} />
              {label}
              <Icon name="arrow-right" />
            </button>
          ))}
        </fieldset>
      </div>
      <figure>
        <Screen view={view} />
        <figcaption>
          <span className="example" aria-live="polite">
            {captions[view]}
          </span>
          <span className="examples">
            <a
              className="watch-search"
              data-time="26"
              href={media("tour.mp4#t=26")}
            >
              <Icon name="play" />
              Watch local search<span>0:26</span>
            </a>
            <a
              className="watch-search sample"
              href={media("Expedition.zip")}
              download
            >
              <Icon name="download-icon" />
              Sample folder<span>ZIP · 5.5 MB</span>
            </a>
          </span>
        </figcaption>
      </figure>
    </section>
  );
};
