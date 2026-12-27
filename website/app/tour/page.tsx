import type { Metadata } from "next";

export const metadata: Metadata = {
  title: "Tour transcript — Strikebrain Viewer",
  description:
    "Read the 72-second Strikebrain Viewer tour, from an expedition folder to on-device image search, Atlas and duplicate review.",
  alternates: { canonical: "/tour" },
};
export { Transcript as default } from "./transcript.tsx";
