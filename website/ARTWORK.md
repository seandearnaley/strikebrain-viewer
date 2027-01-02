# Expedition artwork and captures

## The page

Every capture in [public/media/app](public/media/app/) is a GPUI frame from Strikebrain Viewer 0.20.2 at `93c7b3a`, in the app's light and dark themes. A temporary copy of the source replaced the [offscreen harness](../crates/viewer/tests/shots.rs)'s `main` with one that opens the sample folder, uses the app through its keys and buttons, hides the sidebar and saves frames at 2× scale. The wide captures are 1000 × 620 logical windows, and the slim ones for phones are 430 × 560. Storage is cropped below the line that shows the disk's free space. Atlas is one 430 × 374 window. The list of files beside the first capture is drawn by the page, with the names, sizes and icons the app shows.

Searches ran against a temporary index of the sample folder, with the installed Balanced Q8 model and its media encoder. Each search types its words one frame at a time and then cuts to the finished results, so its pace does not measure the app's speed. “hiker in orange” and “tent under the stars” use the Images filter. “winding forest road” searches every kind.

[lib/captures.ts](lib/captures.ts) names each capture, its sizes and its alternative text. Stills are WebP at quality 84. The animations are made with `img2webp -loop 1` at quality 58 to 76, and each has a still beside it for reduced motion.

## The film

The Viewer windows in the film are actual dark-mode GPUI frames from Strikebrain Viewer 0.17.0 at `e53617bb47144b0b4ebc0e31ad08b6b47959cba4`. A temporary checkout extended the existing [offscreen harness](../crates/viewer/tests/shots.rs) to open the sample folder, run Viewer actions and save frames via `just shot` on macOS. The harness used 1060 × 454 and 1060 × 600 logical windows at 2× scale. The Remotion source uses compressed WebP copies. The UI, thumbnails, inspector, index, results, Atlas and duplicate review all came from Viewer. The film adds editorial cuts, a pointer, zooms and titles. Its pacing does not measure application speed.

The session used temporary `STRIKEBRAIN_VIEWER_STATE` and `STRIKEBRAIN_VIEWER_SEARCH_DIR` paths. Only the installed Balanced Q8 and matching media encoder model files were copied to the temporary model store. The installed Viewer bundle provided llama-server. The demonstration used an independent index of the [fictional Expedition library](public/media/Expedition.zip). The Folders tab reported 41 indexed and one excluded.

A separate Viewer CLI search for “hiker in orange” with limit 5 reported profile `balanced-q8`, `semantic_used=true`, `up_to_date=true` and no warnings. The all-kinds search returned the field notes first. Its three image hits in order were DSC_0027.jpg, Archive/Prints/Final.jpg and DSC_0028.jpg. All three were semantic matches. The app capture uses the Images filter. Rankings and Atlas geometry can vary with the model and folder contents.

## Media and attribution

- The fuchsia lightning mark comes from [Strikebrain-Mark.svg](../brand/Strikebrain-Production-Pack/vectors/Strikebrain-Mark.svg). The local Geist variable font is a web subset. Its [SIL OFL](public/Geist-OFL.txt) accompanies the site.
- Interface icons use [Lucide](https://lucide.dev/) under the [included licenses](public/Lucide-license.txt). GitHub, Linux and Apple symbols come from [Simple Icons](https://simpleicons.org/) (CC0). The Windows symbol uses four squares. Marks identify their respective products.
- The built-in ImageGen tool produced the hiker photograph and a sheet of supporting images. They appear inside the captured app and the sample folder.
- Expedition includes original synthetic field notes, a PDF, route data, sample Rust code, an H.264 sequence made from the generated stills and a synthetic wind waveform. There is no music or personal media. The field materials describe an imaginary route.
- [Remotion inputs](tour/public/frames/) include the stills, motion steps for the waveform, video scrubbing, typed search, Atlas navigation and synchronized zoom. They are sufficient to re-render the edit without running the app.

# ImageGen prompt record

## Lead photograph

```text
One full-bleed jaw-dropping, hyperrealistic professional expedition photograph, very wide landscape 2:1 aspect. Dolomites alpenglow, dramatic layers of jagged granite mountains streaked with snow in midground filling frame, their top halves are glowing intense brilliant orange-gold catching the last sliver of afternoon sunlight, delicate texture in details, shadows deep blue and indigo, PURPLE AND PEACH layers of mist swirling below in valley, natural dusty rose sky with a strip of apricot cloud. In the foreground, positioned EXACTLY IN THE HORIZONTAL CENTER at 61 percent of height, a SINGLE, very distinct, small but clearly defined mountaineer in brilliant vermilion orange hooded alpine jacket and black pants, standing on a dark rocky outcrop catching the low sun, back to viewer, gazing up to the mountains. His height about 14 percent of total image height. The sunlit summit is to his right centered at x=65%, y=10%. Dynamic powerful composition, majestic scale, a classic aspirational cinematic adventure photo with a human story. High detail glacial texture and a sense of height. Warm glowing diffused light. Nothing covers the person's silhouette. No vegetation, no other people, no tents, no visible sun or glare, no border, no watermarks, no UI, no lettering, no deck. Image to the edges.
```

## Expedition contact sheet

```text
A precise contact sheet of 9 stunning standalone high-end professional alpine adventure editorial photographs, in a strict seamless GRID 3 columns by 3 rows of exactly equal size, touching edges, with NO frames, NO gutters, NO borders, no labels, no graphics, no text. Landscape 3:2 aspect ratio overall. Same trip to mountains in the Alps with gorgeous alpenglow. First row: a close-up orange-gold sunset light hitting a mountain peak with clouds underneath the peaks, a small hiker in orange jacket on snowy ridge looking out on mountains, last light over massive mountain range with clouds below it in layers. Second row: a cinematic deep emerald alpine lake in Dolomites, a closeup of ice blue glacier fractures, a single orange tent under a blanket of stars in blue hour in the mountains. Third row: a very small mountaineer in red jacket and black pants walking across the alpine snow field in front of dark peaks, a closeup of an edelweiss flower, a winding mountain road through an alpine evergreen forest shot from above. Each picture is tightly composed, rich deep shades, high contrast, crisp and vibrant with film-like tones, warm yet cool shadows. NO typography, no outlines or spacers. Grid lines are at exactly 1/3 and 2/3 of master width and height.
```
