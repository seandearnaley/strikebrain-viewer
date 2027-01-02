import Link from "next/link";

import { guide, repository } from "../lib/downloads.ts";

export const Footer = () => (
  <footer>
    <div className="wrap">
      <Link className="brand" href="/">
        <picture>
          <img width="28" height="28" src="/media/mark.svg" alt="" />
        </picture>
        Strikebrain Viewer
      </Link>
      <nav aria-label="Footer">
        <Link href="/tour">Tour transcript</Link>
        <a href={guide}>Guide</a>
        <a href={`${repository}/releases`}>Releases</a>
        <a href={repository}>GitHub</a>
      </nav>
    </div>
  </footer>
);
