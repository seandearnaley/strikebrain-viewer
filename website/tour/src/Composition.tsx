import { Field } from "./Field";
import { loadFont } from "@remotion/fonts";
import {
  AbsoluteFill,
  Easing,
  Img,
  Interactive,
  Sequence,
  Track,
  interpolate,
  staticFile,
  useCurrentFrame,
  useVideoConfig,
} from "remotion";
import {
  Browse,
  Sound,
  Video,
  Notes,
  Install,
  Recall,
  Neighbors,
  Atlas,
  Compare,
  Storage,
} from "./Scenes";

void loadFont({
  family: "Geist",
  weight: "100 900",
  url: staticFile("geist.woff2"),
});

const ease = Easing.bezier(0.21, 0.79, 0.23, 1);
const clamp = {
  extrapolateLeft: "clamp",
  extrapolateRight: "clamp",
  easing: ease,
} as const;

const Line = ({ text }: { text: string }) => {
  const f = useCurrentFrame();
  return (
    <div
      style={{
        position: "absolute",
        top: 63,
        left: 100,
        width: 1730,
        color: "white",
        fontSize: 73,
        fontWeight: 650,
        letterSpacing: "-0.048em",
        lineHeight: 1.12,
        display: "flex",
        alignItems: "center",
        gap: 26,
        opacity: interpolate(f, [0, 9], [0, 1], clamp),
        translate: "0px " + interpolate(f, [0, 18], [29, 0], clamp) + "px",
      }}
    >
      <Img src={staticFile("mark.svg")} style={{ width: 82, height: 82 }} />
      <Interactive.Div name="Headline">{text}</Interactive.Div>
    </div>
  );
};
const Rail = () => {
  const f = useCurrentFrame();
  return (
    <div
      style={{
        position: "absolute",
        left: 55,
        top: 1017,
        right: 55,
        height: 4,
        background: "#ffffff29",
        opacity: interpolate(f, [41, 67], [0, 1], clamp),
      }}
    >
      <div
        style={{
          background: "#FF2E93",
          width: (100 * f) / 2040 + "%",
          height: 4,
        }}
      />
    </div>
  );
};

const Finale = () => {
  const f = useCurrentFrame();
  return (
    <AbsoluteFill
      style={{
        color: "white",
        alignItems: "center",
        justifyContent: "center",
        background: "linear-gradient(#02071933,#02071922)",
      }}
    >
      <Img
        src={staticFile("mark.svg")}
        style={{
          width: 186,
          height: 186,
          scale: interpolate(f, [0, 24], [0.62, 1], clamp),
          opacity: interpolate(f, [0, 12], [0, 1], clamp),
        }}
      />
      <Interactive.H1
        name="Product"
        style={{
          fontSize: 142,
          letterSpacing: "-0.069em",
          fontWeight: 720,
          margin: "10px 0 26px",
          lineHeight: 1.1,
          translate: interpolate(f, [0, 22], ["0px 34px", "0px 0px"], clamp),
        }}
      >
        Strikebrain Viewer
      </Interactive.H1>
      <Interactive.Div
        name="Platforms"
        style={{
          fontSize: 54,
          letterSpacing: "-0.028em",
          fontWeight: 510,
          opacity: interpolate(f, [10, 27], [0, 1], clamp),
        }}
      >
        Free and open source for macOS, Windows and Linux
      </Interactive.Div>
    </AbsoluteFill>
  );
};

export const Walkthrough = () => {
  const { fps } = useVideoConfig();
  return (
    <AbsoluteFill
      style={{ background: "#060811", fontFamily: "Geist, sans-serif" }}
    >
      <Field />
      <Sequence durationInFrames={68 * fps} name="Expedition">
        <AbsoluteFill
          style={{
            background: "linear-gradient(#02081ccc, #080b1959 56%, #04060bf9)",
          }}
        />
        <Track name="Viewer">
          <Sequence name="The folder" durationInFrames={9 * fps}>
            <Browse />
          </Sequence>
          <Sequence name="Waveform" from={9 * fps} durationInFrames={4 * fps}>
            <Sound />
          </Sequence>
          <Sequence name="Timeline" from={13 * fps} durationInFrames={4 * fps}>
            <Video />
          </Sequence>
          <Sequence name="Documents" from={17 * fps} durationInFrames={9 * fps}>
            <Notes />
          </Sequence>
          <Sequence
            name="Model and index"
            from={26 * fps}
            durationInFrames={5 * fps}
          >
            <Install />
          </Sequence>
          <Sequence
            name="Hybrid search"
            from={31 * fps}
            durationInFrames={7 * fps}
          >
            <Recall />
          </Sequence>
          <Sequence
            name="Related and similar"
            from={38 * fps}
            durationInFrames={8 * fps}
          >
            <Neighbors />
          </Sequence>
          <Sequence name="Atlas" from={46 * fps} durationInFrames={8 * fps}>
            <Atlas />
          </Sequence>
          <Sequence name="Compare" from={54 * fps} durationInFrames={7 * fps}>
            <Compare />
          </Sequence>
          <Sequence name="Storage" from={61 * fps} durationInFrames={7 * fps}>
            <Storage />
          </Sequence>
        </Track>
        <Track name="Titles">
          <Sequence name="Opening" from={32} durationInFrames={106}>
            <Line text="Strikebrain Viewer" />
          </Sequence>
          <Sequence name="Gallery" from={138} durationInFrames={132}>
            <Line text="One gallery for the whole trip." />
          </Sequence>
          <Sequence name="Audio" from={9 * fps} durationInFrames={4 * fps}>
            <Line text="Follow the waveform of a field recording." />
          </Sequence>
          <Sequence name="Video" from={13 * fps} durationInFrames={4 * fps}>
            <Line text="Scrub through clips to find base camp." />
          </Sequence>
          <Sequence name="Route" from={17 * fps} durationInFrames={5 * fps}>
            <Line text="Read the guide and the route diagram." />
          </Sequence>
          <Sequence name="CSV" from={22 * fps} durationInFrames={4 * fps}>
            <Line text="Switch from table to text. Check the code." />
          </Sequence>
          <Sequence name="Index" from={26 * fps} durationInFrames={5 * fps}>
            <Line text="Add local embeddings with an optional model." />
          </Sequence>
          <Sequence name="Words" from={31 * fps} durationInFrames={7 * fps}>
            <Line text="Forgot the filename? Describe the scene." />
          </Sequence>
          <Sequence name="Rail" from={38 * fps} durationInFrames={4 * fps}>
            <Line text="Open Related to see other takes." />
          </Sequence>
          <Sequence name="Seed" from={42 * fps} durationInFrames={4 * fps}>
            <Line text="Use the photo itself with Find Similar." />
          </Sequence>
          <Sequence name="Map" from={46 * fps} durationInFrames={8 * fps}>
            <Line text="Zoom into a cluster of files in Atlas." />
          </Sequence>
          <Sequence name="Pairs" from={54 * fps} durationInFrames={7 * fps}>
            <Line text="Check two shots. Zoom them in sync." />
          </Sequence>
          <Sequence name="Size" from={61 * fps} durationInFrames={110}>
            <Line text="See what takes up space." />
          </Sequence>
          <Sequence name="Duplicates" from={1940} durationInFrames={100}>
            <Line text="Review duplicates before you decide." />
          </Sequence>
        </Track>
        <Rail />
      </Sequence>
      <Sequence name="Identity" from={68 * fps} durationInFrames={4 * fps}>
        <Finale />
      </Sequence>
    </AbsoluteFill>
  );
};
