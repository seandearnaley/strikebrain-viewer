import {
  AbsoluteFill,
  CanvasImage,
  Easing,
  interpolate,
  staticFile,
  useCurrentFrame,
  useVideoConfig,
} from "remotion";

type Key = [seconds: number, x: number, y: number, zoom: number];
type Pointer = [seconds: number, x: number, y: number, click?: boolean];
type Frame = [seconds: number, file: string];
type Props = {
  frames: Frame[];
  camera: Key[];
  pointer?: Pointer[];
  tall?: boolean;
  opening?: boolean;
};

const tween = (time: number, keys: number[][], i: number) =>
  keys.length === 1
    ? keys[0][i]
    : interpolate(
        time,
        keys.map((k) => k[0]),
        keys.map((k) => k[i]),
        {
          extrapolateLeft: "clamp",
          extrapolateRight: "clamp",
          easing: Easing.bezier(0.55, 0.02, 0.2, 1),
        },
      );

function Cursor({
  points,
  time,
  scale,
}: {
  points: Pointer[];
  time: number;
  scale: number;
}) {
  const path = points.map(([s, x, y]) => [s, x, y]);
  const click = points.filter((p) => p[3] && p[0] <= time).pop();
  const elapsed = click ? time - click[0] : 1;
  const pulse = Math.min(elapsed / 0.42, 1);
  return (
    <div
      style={{
        position: "absolute",
        top: tween(time, path, 2),
        left: tween(time, path, 1),
        scale: 1 / scale,
        transformOrigin: "0 0",
        opacity: Math.min(
          1,
          (time - points[0][0] + 0.2) * 5,
          (points[points.length - 1][0] + 0.32 - time) * 4,
        ),
      }}
    >
      {pulse < 1 && (
        <div
          style={{
            position: "absolute",
            left: -46,
            top: -46,
            width: 92,
            height: 92,
            boxSizing: "border-box",
            borderRadius: "50%",
            border: "6px solid #FF2E93",
            background: "#ff2e9333",
            scale: 0.16 + pulse,
            opacity: 1 - pulse,
          }}
        />
      )}
      <svg
        width="43"
        height="52"
        viewBox="-4 -4 43 52"
        style={{
          filter: "drop-shadow(0 3px 4px #0009)",
          scale: 1 - 0.22 * Math.sin(Math.min(pulse * 2, 1) * Math.PI),
        }}
      >
        <path
          d="M1 1L3 37L12 28L20 43L28 39L20 24L34 23Z"
          stroke="#16161b"
          strokeWidth="2.8"
          strokeLinejoin="round"
          fill="white"
        />
      </svg>
    </div>
  );
}

export function Camera({
  frames,
  camera,
  pointer,
  tall = false,
  opening = false,
}: Props) {
  const f = useCurrentFrame();
  const { fps } = useVideoConfig();
  const time = f / fps;
  const [, name] = frames.filter(([start]) => start <= time).pop() ?? frames[0];
  const height = tall ? 600 : 454;
  const zoom = tween(time, camera, 3);
  const scale = (zoom * 1820) / 1060;
  const cap = (value: number, half: number, max: number) =>
    Math.min(Math.max(value, half), max - half);
  const left = 910 - cap(tween(time, camera, 1), 910 / scale, 1060) * scale;
  const top = 389 - cap(tween(time, camera, 2), 389 / scale, height) * scale;
  const reveal = opening
    ? interpolate(time, [0.2, 1.85], [0, 1], {
        extrapolateLeft: "clamp",
        extrapolateRight: "clamp",
        easing: Easing.bezier(0.65, 0, 0.18, 1),
      })
    : 1;
  return (
    <AbsoluteFill
      style={{
        alignItems: "center",
        justifyContent: "center",
        translate: "0px " + 50 * reveal + "px",
        scale: 1 + (1 - reveal) * 0.42,
      }}
    >
      <div
        style={{
          position: "relative",
          width: 1820,
          height: 778,
          borderRadius: 22,
          overflow: "hidden",
          background: "#191817",
          boxShadow: "0 0 0 2px #ffffff1f,0 30px 70px #0f0d0b80",
        }}
      >
        <div
          style={{
            position: "absolute",
            width: 1060,
            height,
            left,
            top,
            scale,
            transformOrigin: "0 0",
          }}
        >
          <CanvasImage
            src={staticFile("frames/" + name + ".webp")}
            width={2120}
            height={height * 2}
            style={{ display: "block", width: 1060, height }}
          />
          {pointer && <Cursor time={time} points={pointer} scale={scale} />}
        </div>
      </div>
    </AbsoluteFill>
  );
}
