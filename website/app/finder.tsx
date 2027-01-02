"use client";
import { useState } from "react";

import type { CaptureName } from "../lib/captures.ts";
import { Capture } from "./capture.tsx";
import { Icon } from "./glyph.tsx";
import { Tabs } from "./tabs.tsx";

const searches: { name: CaptureName; query: string; result: string }[] = [
  {
    name: "hiker",
    query: "hiker in orange",
    result:
      "The first three results are photos of the hiker. Their names are DSC_0027, Final and DSC_0028.",
  },
  {
    name: "tent",
    query: "tent under the stars",
    result:
      "Basecamp.jpg comes first. Its name mentions neither a tent nor the stars.",
  },
  {
    name: "road",
    query: "winding forest road",
    result:
      "Hairpins.jpg comes first. Second is Crossing.mp4, a video that opens on the same road.",
  },
];

export const Finder = () => {
  const [selected, setSelected] = useState(0);
  const { name, result } = searches[selected];
  return (
    <div className="finder">
      <Tabs
        id="query"
        label="Example searches"
        className="queries"
        selected={selected}
        onSelect={setSelected}
      >
        {searches.map(({ name: key, query }) => ({
          key,
          content: (
            <>
              <Icon name="search" />
              {query}
            </>
          ),
        }))}
      </Tabs>
      <div role="tabpanel" id="query-panel" aria-labelledby={`query-${name}`}>
        <Capture key={name} name={name} />
        <p className="caption">{result}</p>
      </div>
    </div>
  );
};
