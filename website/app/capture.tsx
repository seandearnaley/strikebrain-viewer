import { capture, dark, narrow, source } from "../lib/captures.ts";
import type { CaptureName } from "../lib/captures.ts";

const reduced = "(prefers-reduced-motion: reduce)";

// The browser takes the first source that matches, so the narrowest conditions come first and the
// wide, light capture is the image itself.
const sources = (name: CaptureName) => {
  const { moving, wide, slim } = capture(name);
  const widths = [
    ...(slim ? [{ width: "slim", size: slim, query: [narrow] } as const] : []),
    { width: "wide", size: wide, query: [] } as const,
  ];
  return (moving ? [true, false] : [false]).flatMap((still) =>
    widths.flatMap(({ width, size, query }) =>
      (["dark", "light"] as const).map((theme) => ({
        file: source(name, width, theme, still),
        size,
        media: [
          ...(still ? [reduced] : []),
          ...query,
          ...(theme === "dark" ? [dark] : []),
        ].join(" and "),
      }))
    )
  );
};

export const Capture = ({
  name,
  eager = false,
}: {
  name: CaptureName;
  eager?: boolean;
}) => {
  const { alt, moving, wide } = capture(name);
  return (
    <a
      className="screen"
      href={source(name, "wide", "light", moving)}
      aria-haspopup="dialog"
      aria-label={`Enlarge: ${alt}`}
    >
      <picture>
        {sources(name)
          .filter(({ media }) => media !== "")
          .map(({ file, size, media }) => (
            <source
              key={file}
              media={media}
              srcSet={file}
              width={size[0]}
              height={size[1]}
            />
          ))}
        <img
          src={source(name, "wide", "light")}
          alt={alt}
          width={wide[0]}
          height={wide[1]}
          loading={eager ? "eager" : "lazy"}
          decoding={eager ? "sync" : "async"}
          fetchPriority={eager ? "high" : undefined}
        />
      </picture>
    </a>
  );
};
