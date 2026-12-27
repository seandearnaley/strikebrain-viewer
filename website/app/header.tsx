"use client";
import { useEffect, useRef, useState } from "react";

import { mountFields } from "../lib/animation.ts";
import { guide, repository } from "../lib/downloads.ts";
import { media } from "../lib/media.ts";
import { Icon } from "./glyph.tsx";

export const Header = () => {
  const motion = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLButtonElement>(null);
  const [open, setOpen] = useState(false);
  useEffect(
    () => (motion.current ? mountFields(motion.current) : undefined),
    []
  );
  useEffect(() => {
    const abort = new AbortController();
    const cleanup = () => {
      abort.abort();
    };
    if (!open) {
      return cleanup;
    }
    const options = { signal: abort.signal };
    const close = (event: Event) => {
      if (
        event.target instanceof Node &&
        menu.current?.contains(event.target) !== true
      ) {
        setOpen(false);
      }
    };
    document.addEventListener("click", close, options);
    document.addEventListener(
      "focusin",
      (event) => {
        if (event.target instanceof Element && !event.target.closest("#nav")) {
          close(event);
        }
      },
      options
    );
    document.addEventListener(
      "keydown",
      (event) => {
        if (event.key === "Escape") {
          setOpen(false);
          menu.current?.focus();
        }
      },
      options
    );
    return cleanup;
  }, [open]);
  return (
    <header className="mast wrap">
      <a className="brand" href="#top">
        <picture>
          <img src="/media/mark.svg" alt="" width="44" height="44" />
        </picture>
        Strikebrain Viewer
      </a>
      <button
        ref={motion}
        type="button"
        className="motion"
        hidden
        aria-label="Pause background animation"
        title="Pause background animation"
      >
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <circle cx="12" cy="12" r="10" />
          <path d="M10 9v6m4-6v6" />
        </svg>
      </button>
      <button
        ref={menu}
        type="button"
        className="menu"
        aria-expanded={open}
        aria-controls="nav"
        aria-label="Navigation menu"
        onClick={() => {
          setOpen((value) => !value);
        }}
      >
        <Icon name="menu" />
      </button>
      <nav id="nav" aria-label="Main">
        <a href="#features">Features</a>
        <a href="#embeddings">Embeddings</a>
        <a href={guide}>
          Guide <Icon name="arrow-up-right" external />
        </a>
        <a href={repository}>
          <svg aria-hidden="true" className="git">
            <use href={media("icons.svg#github")} />
          </svg>
          GitHub <Icon name="arrow-up-right" external />
        </a>
      </nav>
    </header>
  );
};
