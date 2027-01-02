"use client";
import Link from "next/link";
import type { MouseEvent } from "react";

import { guide, repository } from "../lib/downloads.ts";
import { Icon } from "./glyph.tsx";

const sections = ["Search", "Speed", "Features", "Formats"];
const close = (event: MouseEvent) => {
  const nav = event.currentTarget.closest("nav");
  if (nav?.matches(":popover-open") === true) {
    nav.hidePopover();
  }
};

export const Header = () => (
  <header className="mast">
    <div className="wrap">
      <Link className="brand" href="/">
        <picture>
          <img src="/media/mark.svg" alt="" width="32" height="32" />
        </picture>
        Strikebrain Viewer
      </Link>
      <nav id="nav" aria-label="Main" popover="auto">
        {sections.map((name) => (
          <Link key={name} href={`/#${name.toLowerCase()}`} onClick={close}>
            {name}
          </Link>
        ))}
        <a href={guide}>Guide</a>
        <a href={repository}>GitHub</a>
      </nav>
      <Link className="button" href="/#download">
        Download
      </Link>
      <button
        type="button"
        className="menu"
        popoverTarget="nav"
        aria-label="Navigation menu"
      >
        <Icon name="menu" />
      </button>
    </div>
  </header>
);
