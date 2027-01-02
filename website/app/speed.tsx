import { repository } from "../lib/downloads.ts";

declare module "react" {
  interface CSSProperties {
    "--frame"?: string;
    "--share"?: string;
  }
}

const frame = 16.7;
const scale = 20;
const times = [
  ["Scroll a gallery of 100,000 files", 0.33, "0.33 ms"],
  ["Expand a tree of 1,000,000 entries", 1.6, "1.6 ms"],
  ["Search names and text", 2, "< 2 ms"],
  ["Return from a file to that gallery", 3.6, "3.6 ms"],
  ["Filter a tree of 1,000,000 entries", 4.6, "4.6 ms"],
  ["Open that gallery with every file checked", 5.6, "5.6 ms"],
  ["Search by meaning", 15.7, "15.7 ms"],
] as const;

const percent = (ms: number) => `${(ms / scale) * 100}%`;

export const Speed = () => (
  <section className="band" id="speed" aria-labelledby="speed-title">
    <div className="wrap">
      <div className="head">
        <h2 id="speed-title">Most of it fits in one frame.</h2>
        <p>
          A 60 Hz screen draws a new frame every {frame} ms. These times were
          measured in release builds on an Apple M4 Max.
        </p>
      </div>
      <table
        className="speed"
        style={{ "--share": percent(frame), "--frame": percent(frame) }}
      >
        <caption>
          <span>One frame, {frame} ms</span>
        </caption>
        <thead>
          <tr>
            <th scope="col">Action</th>
            <th scope="col">Time</th>
          </tr>
        </thead>
        <tbody>
          {times.map(([action, ms, text]) => (
            <tr key={action}>
              <th scope="row">{action}</th>
              <td>
                <span>{text}</span>
                <span className="track">
                  <span className="bar" style={{ "--share": percent(ms) }} />
                </span>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <p className="note">
        Where a benchmark gives a range, this is its slow end. Search by meaning
        is a median: one query in twenty takes 17.4 ms or more. Reading 1.65
        million entries from disk takes 1.85 seconds.{" "}
        <a href={`${repository}#performance`}>See the full measurements</a>
      </p>
    </div>
  </section>
);
