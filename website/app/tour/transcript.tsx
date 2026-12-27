import Link from "next/link";

import { chapters, timestamp } from "../../lib/chapters.ts";
import { media } from "../../lib/media.ts";

const Chapter = ({ index }: { index: number }) => {
  const { start } = chapters[index];
  return <a href={`/media/tour.mp4#t=${start}`}>{timestamp(start)}</a>;
};
export const Transcript = () => (
  <>
    <a className="skip" href="#main">
      Skip to content
    </a>{" "}
    <header className="mast wrap">
      {" "}
      <Link className="brand" href="/">
        <picture>
          <img src="/media/mark.svg" alt="" width="44" height="44" />
        </picture>
        Strikebrain Viewer
      </Link>{" "}
      <Link href="/#features">Features</Link>{" "}
    </header>{" "}
    <main id="main" className="transcript">
      {" "}
      <h1>Tour transcript</h1>{" "}
      <p>
        {" "}
        The expedition team comes home with a folder full of photos, sound,
        footage and notes. Which photo shows the hiker in the orange
        jacket?{" "}
      </p>{" "}
      <p>
        This is a silent tour with on-screen titles. The timestamps open the
        video at each chapter.
      </p>{" "}
      <a className="button" href={media("tour.mp4")}>
        Watch the tour · 1:12
      </a>{" "}
      <h2>
        <Chapter index={0} />
        One gallery for the whole trip
      </h2>{" "}
      <p>
        {" "}
        A hiker stands above the clouds, facing a sunlit ridge. The camera pulls
        back to reveal Strikebrain Viewer. The Expedition folder is open on the
        left and the photo, DSC_0028.jpg, fills the stage. Selecting the folder
        brings up a gallery of photographs, waveforms and filmstrips.{" "}
      </p>{" "}
      <h2>
        <Chapter index={1} />
        Follow a field recording
      </h2>{" "}
      <p>
        {" "}
        The playhead moves across the stereo waveform of Alpine wind.wav. The
        pointer selects Crossing.mp4 and scrubs along its filmstrip, past a
        winding road to a glowing orange tent at base camp.{" "}
      </p>{" "}
      <h2>
        <Chapter index={2} />
        Read the route
      </h2>{" "}
      <p>
        {" "}
        The <a href={media("pdf.webp")}>PDF field guide</a> opens on the western
        ridge. The next file is a Markdown note with a Mermaid diagram of the
        route. Viewer shows the <a href={media("table.webp")}>CSV as a table</a>
        , switches to the original text and opens the{" "}
        <a href={media("code.webp")}>Rust source</a> for an ascent
        calculation.{" "}
      </p>{" "}
      <h2>
        <Chapter index={3} />
        Describe the scene
      </h2>{" "}
      <p>
        {" "}
        Index Settings shows the optional Balanced (Q8) model and media encoder
        installed locally. The <a href={media("settings.webp")}>
          Folders tab
        </a>{" "}
        shows 41 items indexed and one excluded. This index lets Viewer compare
        what a phrase means with what a photo shows.{" "}
      </p>{" "}
      <p>
        {" "}
        At 0:31, the words “hiker in orange” appear in Search. The Images filter
        narrows the results. The first three thumbnails show the hiker in
        DSC_0027.jpg, Final.jpg and DSC_0028.jpg. None of the filenames mention
        a hiker.{" "}
      </p>{" "}
      <h2>
        <Chapter index={4} />
        Find other takes
      </h2>{" "}
      <p>
        {" "}
        The photo from the opening returns. Related displays nearby matches
        beside it. Find Similar uses the photo itself as the query. A copy named
        Final.jpg in Archive/Prints appears first, followed by the other shot of
        the hiker.{" "}
      </p>{" "}
      <h2>
        <Chapter index={5} />
        Explore Atlas
      </h2>{" "}
      <p>
        {" "}
        The gallery changes to a map. The pointer pans across the indexed folder
        and zooms into a <a href={media("detail8.webp")}>cluster of photos</a>.
        Selecting Dusk.jpg opens a preview beside the map.{" "}
      </p>{" "}
      <h2>
        <Chapter index={6} />
        Compare two frames
      </h2>{" "}
      <p>
        {" "}
        The pointer checks the two hiker photos and chooses Compare. Both shots
        appear side by side. With Sync on, each zoom step brings the details of
        both landscapes closer.{" "}
      </p>{" "}
      <h2>
        <Chapter index={7} />
        Review duplicates
      </h2>{" "}
      <p>
        {" "}
        Storage shows the folder as a treemap and then a pie chart. In{" "}
        <a href={media("duplicates.webp")}>Duplicates</a>, the original and
        Final.jpg appear together for review. Both files stay in place.{" "}
      </p>{" "}
      <p>
        {" "}
        The pink lightning mark appears above the name Strikebrain Viewer. The
        closing title reads “Free and open source for macOS, Windows and
        Linux”.{" "}
      </p>{" "}
      <Link className="button" href="/#download">
        Download Viewer
      </Link>{" "}
      <p>
        {" "}
        To try the same search, download the{" "}
        <a href={media("Expedition.zip")} download>
          fictional Expedition folder (ZIP, 5.5 MB)
        </a>
        . Unpack it, open it in Viewer and install the Balanced model with the
        media encoder. Once the folder is indexed, search for “hiker in orange”
        and choose Images.{" "}
      </p>{" "}
    </main>
  </>
);
