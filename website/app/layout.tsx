import type { Metadata, Viewport } from "next";
import type { ReactNode } from "react";

import "./site.css";

export const metadata: Metadata = {
  metadataBase: new URL("https://strikebrain.brainstrike.ai"),
  title: "Strikebrain Viewer — Native file viewer for macOS, Windows and Linux",
  description:
    "Explore images, audio, video, documents and code together. A free native Rust viewer with optional on-device semantic search for macOS, Windows and Linux.",
  icons: { icon: "/favicon.svg", apple: "/apple-touch-icon.png" },
  openGraph: {
    images: [
      {
        url: "/media/poster.webp",
        width: 1152,
        height: 648,
        alt: "An expedition photo open in Strikebrain Viewer",
      },
    ],
  },
};
export const viewport: Viewport = { themeColor: "#030d31" };
export default function Layout({ children }: { children: ReactNode }) {
  return (
    <html lang="en">
      <head>
        <link
          as="font"
          crossOrigin="anonymous"
          href="/media/geist.woff2"
          rel="preload"
          type="font/woff2"
        />
      </head>
      <body id="top">{children}</body>
    </html>
  );
}
