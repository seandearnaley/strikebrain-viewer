export const chapters = [
  {
    start: 0,
    title: "Browse & view",
    summary: "From one quick preview to a whole library.",
  },
  {
    start: 9,
    title: "Audio & video",
    summary: "Audition a take or scrub to the right frame.",
  },
  {
    start: 17,
    title: "Documents & code",
    summary: "Read the field notes beside the footage.",
  },
  {
    start: 26,
    title: "Local search",
    summary: "Search names and text, then add meaning.",
  },
  {
    start: 38,
    title: "Find Similar",
    summary: "Start with a file, a crop or a loop.",
  },
  {
    start: 46,
    title: "Semantic Atlas",
    summary: "Explore an indexed folder as a map.",
  },
  {
    start: 54,
    title: "Compare & inspect",
    summary: "See the same detail across two to four files.",
  },
  {
    start: 61,
    title: "Storage & organizing",
    summary: "Measure space and review possible duplicates.",
  },
] as const;
export const timestamp = (seconds: number) =>
  `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
