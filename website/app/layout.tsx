import type { Metadata, Viewport } from "next";
import type { ReactNode } from "react";

import "./site.css";

export const metadata: Metadata = {
  metadataBase: new URL("https://strikebrain.brainstrike.ai"),
  title: "Strikebrain Viewer — Native file viewer for macOS, Windows and Linux",
  description:
    "Open a whole folder of photos, sound, video, PDFs, notes, tables and code in one fast native window. Free for macOS, Windows and Linux, with optional on-device search by meaning.",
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
export const viewport: Viewport = {
  colorScheme: "light dark",
  themeColor: [
    { media: "(prefers-color-scheme: light)", color: "#fdfdfc" },
    { media: "(prefers-color-scheme: dark)", color: "#191715" },
  ],
};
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
