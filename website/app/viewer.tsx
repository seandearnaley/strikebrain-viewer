"use client";
import { useEffect, useRef, useState } from "react";

import { dark, narrow, source } from "../lib/captures.ts";
import type { CaptureName } from "../lib/captures.ts";
import { Capture } from "./capture.tsx";
import { Icon } from "./glyph.tsx";
import { Tabs } from "./tabs.tsx";

const files: {
  name: CaptureName;
  icon: string;
  title: string;
  size: string;
}[] = [
  {
    name: "folder",
    icon: "folder-open",
    title: "Expedition",
    size: "5.4 MB",
  },
  {
    name: "sound",
    icon: "file-music",
    title: "Alpine wind.wav",
    size: "947.5 KB",
  },
  {
    name: "video",
    icon: "file-play",
    title: "Crossing.mp4",
    size: "725.3 KB",
  },
  {
    name: "photo",
    icon: "file-image",
    title: "DSC_0028.jpg",
    size: "925.8 KB",
  },
  {
    name: "pdf",
    icon: "file-text",
    title: "Field guide.pdf",
    size: "365.2 KB",
  },
  { name: "notes", icon: "file-text", title: "Field notes.md", size: "421 B" },
  {
    name: "table",
    icon: "file-spreadsheet",
    title: "Route.csv",
    size: "178 B",
  },
  { name: "code", icon: "file-code", title: "Trail.rs", size: "241 B" },
];
const pace = 480;

// Fetches the captures this visitor would see, so that each file opens at once.
const fetchAll = async () => {
  const width = matchMedia(narrow).matches ? "slim" : "wide";
  const theme = matchMedia(dark).matches ? "dark" : "light";
  await Promise.all(
    files.map(async ({ name }) => {
      const image = new Image();
      image.src = source(name, width, theme);
      await image.decode();
    })
  );
};

const savesData = () => {
  const connection: unknown = Reflect.get(navigator, "connection");
  return (
    typeof connection === "object" &&
    connection !== null &&
    "saveData" in connection &&
    connection.saveData === true
  );
};
const wanted = () =>
  !matchMedia("(prefers-reduced-motion: reduce)").matches && !savesData();

export const Viewer = () => {
  const root = useRef<HTMLDivElement>(null);
  const [selected, setSelected] = useState(0);
  useEffect(() => {
    const abort = new AbortController();
    const { signal } = abort;
    const stop = () => {
      abort.abort();
    };
    const view = root.current;
    if (!view || !wanted()) {
      return stop;
    }
    for (const event of ["pointerdown", "keydown", "focusin"]) {
      view.addEventListener(event, stop, { signal });
    }
    let timer: ReturnType<typeof setInterval> | undefined;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (!entry.isIntersecting) {
          return;
        }
        observer.disconnect();
        let index = 0;
        timer = setInterval(() => {
          index = (index + 1) % files.length;
          setSelected(index);
          if (index === 0) {
            clearInterval(timer);
          }
        }, pace);
      },
      { threshold: 0.5 }
    );
    signal.addEventListener("abort", () => {
      observer.disconnect();
      clearInterval(timer);
    });
    const start = async () => {
      try {
        await fetchAll();
      } catch {
        return;
      }
      if (!signal.aborted) {
        observer.observe(view);
      }
    };
    void start();
    return stop;
  }, []);
  useEffect(() => {
    const list = root.current?.querySelector(".files");
    const row = list?.children[selected];
    if (list && row instanceof HTMLElement) {
      list.scrollTo({ left: row.offsetLeft - 16 });
    }
  }, [selected]);
  const { name } = files[selected];
  return (
    <div className="viewer" ref={root}>
      <div className="sidebar">
        <p className="columns" aria-hidden="true">
          <span>Name</span>
          <span>Size</span>
        </p>
        <Tabs
          id="file"
          label="Files in the Expedition folder"
          className="files"
          selected={selected}
          onSelect={setSelected}
        >
          {files.map(({ name: key, icon, title, size }) => ({
            key,
            content: (
              <>
                <Icon name={icon} />
                <span>{title}</span>
                <span className="size">{size}</span>
              </>
            ),
          }))}
        </Tabs>
      </div>
      <div
        className="stage"
        role="tabpanel"
        id="file-panel"
        aria-labelledby={`file-${name}`}
      >
        <Capture key={name} name={name} eager />
      </div>
    </div>
  );
};
