import { Composition } from "remotion";
import { Walkthrough } from "./Composition";

export const RemotionRoot = () => (
  <Composition
    id="Expedition"
    component={Walkthrough}
    width={1920}
    height={1080}
    fps={30}
    durationInFrames={2160}
    defaultProps={{}}
  />
);
