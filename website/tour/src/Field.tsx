import { useLayoutEffect, useRef } from "react";
import { useCurrentFrame, useVideoConfig } from "remotion";
import { createField } from "../../lib/field";

export const Field = () => {
  const canvas = useRef<HTMLCanvasElement>(null);
  const draw = useRef<(seconds: number) => void>(() => {});
  const frame = useCurrentFrame();
  const { width, height, fps } = useVideoConfig();
  const fieldHeight = Math.round(height * 1.36);

  useLayoutEffect(() => {
    if (canvas.current) {
      draw.current = createField(canvas.current, width, fieldHeight);
    }
  }, [width, fieldHeight]);

  useLayoutEffect(() => {
    draw.current(frame / fps);
  }, [frame, fps, width, fieldHeight]);

  return (
    <canvas
      ref={canvas}
      style={{
        position: "absolute",
        inset: 0,
        width,
        height: fieldHeight,
        background: [
          "radial-gradient(ellipse 40% 18% at 50% 67%,#ffae5c,#fe5c50ae 42%,transparent)",
          "radial-gradient(ellipse 57% 34% at 51% 75%,#fd277d,#cf1d8b99 50%,transparent)",
          "radial-gradient(ellipse 48% 54% at 94% 59%,#97217e,#4b177799 53%,transparent)",
          "radial-gradient(ellipse 48% 54% at 6% 59%,#2e39bf,#13278171 60%,transparent)",
          "linear-gradient(#010621,#071758 46%,#281980 68%,#06070d)",
        ].join(","),
      }}
    />
  );
};
