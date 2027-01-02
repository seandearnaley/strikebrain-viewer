"use client";
import Link from "next/link";
import { useEffect, useRef, useState } from "react";

import { chapters, timestamp } from "../lib/chapters.ts";
import { media } from "../lib/media.ts";
import { Icon } from "./glyph.tsx";

const play = (video: HTMLVideoElement, time: number) => {
  if (video.hasAttribute("src")) {
    video.currentTime = time;
  } else {
    video.poster = "/media/poster.webp";
    video.src = time === 0 ? media("tour.mp4") : media(`tour.mp4#t=${time}`);
  }
  const blocked = (error: unknown) => {
    if (error instanceof DOMException && error.name === "NotAllowedError") {
      video.focus();
    }
  };
  video.play().catch(blocked);
};
const chapterAt = (time: number) =>
  Math.max(
    0,
    chapters.findLastIndex(({ start }) => start <= time)
  );

export const Dialogs = () => {
  const player = useRef<HTMLDialogElement>(null);
  const movie = useRef<HTMLVideoElement>(null);
  const preview = useRef<HTMLDialogElement>(null);
  const canvas = useRef<HTMLElement>(null);
  const [picture, setPicture] = useState<{ src: string; alt: string }>();
  const [zoomed, setZoomed] = useState(false);
  const [current, setCurrent] = useState(0);
  const [failure, setFailure] = useState(false);
  useEffect(() => {
    const open = (event: MouseEvent) => {
      if (
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.shiftKey ||
        event.altKey ||
        !(event.target instanceof Element)
      ) {
        return;
      }
      const link = event.target.closest("a");
      if (!link) {
        return;
      }
      if (
        link.dataset.time !== undefined &&
        movie.current &&
        player.current?.showModal
      ) {
        event.preventDefault();
        const start = Number(link.dataset.time);
        setFailure(false);
        player.current.showModal();
        setCurrent(chapterAt(start));
        play(movie.current, start);
      }
      const image = link.querySelector("img");
      if (
        link.classList.contains("screen") &&
        image &&
        preview.current?.showModal
      ) {
        event.preventDefault();
        setPicture({ src: image.currentSrc || link.href, alt: image.alt });
        setZoomed(false);
        preview.current.showModal();
      }
    };
    document.addEventListener("click", open);
    return () => {
      document.removeEventListener("click", open);
    };
  }, []);
  const jump = (index: number) => {
    if (!movie.current || index < 0 || index >= chapters.length) {
      return;
    }
    setCurrent(index);
    play(movie.current, chapters[index].start);
  };
  const zoom = (x = 0.5, y = 0.5) => {
    setZoomed(!zoomed);
    requestAnimationFrame(() => {
      const area = canvas.current;
      if (area) {
        area.scrollTo(
          area.scrollWidth * x - area.clientWidth / 2,
          area.scrollHeight * y - area.clientHeight / 2
        );
      }
    });
  };
  return (
    <>
      <dialog
        id="player"
        aria-labelledby="movie-title"
        ref={player}
        onClose={() => {
          const video = movie.current;
          if (video && player.current?.open === false) {
            video.pause();
            video.removeAttribute("src");
            video.load();
          }
        }}
        closedby="any"
      >
        <div className="bar-top">
          <h2 id="movie-title">Tour</h2>
          <Link href="/tour">Transcript</Link>
          <button
            type="button"
            className="close"
            aria-label="Close tour"
            onClick={() => player.current?.close()}
          >
            <Icon name="x" />
          </button>
        </div>
        <video
          ref={movie}
          controls
          playsInline
          muted
          preload="none"
          aria-label="Silent walkthrough of Strikebrain Viewer with on-screen titles"
          aria-describedby="movie-title"
          onTimeUpdate={(event) => {
            setCurrent(chapterAt(event.currentTarget.currentTime));
          }}
          onError={() => {
            setFailure(true);
          }}
        />
        <p className="failure" hidden={!failure}>
          Playback unavailable. <Link href="/tour">Transcript</Link> or{" "}
          <a href={media("tour.mp4")}>open the video</a>.
        </p>
        <div className="transport">
          <button
            type="button"
            className="prev"
            aria-label="Previous chapter"
            disabled={current === 0}
            onClick={() => {
              jump(current - 1);
            }}
          >
            <Icon name="arrow-left" />
          </button>
          <select
            aria-label="Tour chapter"
            value={chapters[current].start}
            onChange={(event) => {
              jump(event.currentTarget.selectedIndex);
            }}
          >
            {chapters.map(({ start, title }) => (
              <option key={start} value={start}>
                {timestamp(start)} · {title}
              </option>
            ))}
          </select>
          <button
            type="button"
            className="next"
            aria-label="Next chapter"
            disabled={current === chapters.length - 1}
            onClick={() => {
              jump(current + 1);
            }}
          >
            <Icon name="arrow-right" />
          </button>
          <a
            href={media("tour.mp4")}
            download="Strikebrain-Viewer-Tour.mp4"
            title="Save video"
            aria-label="Save video"
          >
            <Icon name="download-icon" />
          </a>
        </div>
      </dialog>
      <dialog
        id="lightbox"
        ref={preview}
        closedby="any"
        aria-labelledby="photo-title"
      >
        <div className="bar-top">
          <h2 id="photo-title">Viewer preview</h2>
          <button
            type="button"
            className="zoom"
            aria-pressed={zoomed}
            aria-label={zoomed ? "Zoom out" : "Zoom in"}
            onClick={() => {
              zoom();
            }}
          >
            <Icon name={zoomed ? "zoom-out" : "zoom-in"} />
          </button>
          <button
            type="button"
            className="close"
            aria-label="Close preview"
            onClick={() => preview.current?.close()}
          >
            <Icon name="x" />
          </button>
        </div>
        <section
          className={zoomed ? "canvas zoomed" : "canvas"}
          ref={canvas}

          aria-label="App screenshot"
        >
          {picture && (
            <button
              className="detail"
              type="button"
              aria-label={zoomed ? "Fit screenshot" : "Enlarge screenshot"}
              onClick={(event) => {
                const rect = event.currentTarget.getBoundingClientRect();
                if (event.detail === 0) {
                  zoom();
                } else {
                  zoom(
                    (event.clientX - rect.left) / rect.width,
                    (event.clientY - rect.top) / rect.height
                  );
                }
              }}
            >
              <picture>
                <img alt={picture.alt} src={picture.src} />
              </picture>
            </button>
          )}
        </section>
        <p>{picture?.alt}</p>
      </dialog>
    </>
  );
};
