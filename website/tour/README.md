# Expedition

The editable Strikebrain Viewer tour is a 1920 × 1080, 30 fps, 2,160-frame Remotion composition. It is silent, with on-screen titles. All visual assets are local. Run the following commands in this directory with Node 22.13 or newer.

```sh
npm ci
npm run dev
```

Choose **Expedition** in Studio. [Composition.tsx](src/Composition.tsx) holds sequences and editable titles. [Scenes.tsx](src/Scenes.tsx) chooses the captures and defines camera and pointer keyframes in seconds relative to each scene. The positions are logical app pixels, rendered at twice that size. [Camera.tsx](src/Camera.tsx) interpolates the viewport and cursor over the captured screens. [Field.tsx](src/Field.tsx) drives the shared [canvas animation](../lib/field.ts) from the frame number. Keep the sibling lib folder beside the tour when moving the project. See [capture notes](../ARTWORK.md) for the source material.

## Render

```sh
npm run lint
npm run render
ffmpeg -i out/tour.mp4 -c:v libx264 -preset medium -crf 20 -pix_fmt yuv420p -movflags +faststart -g 60 -an -y ../public/media/tour.mp4
ffmpeg -v error -i ../public/media/tour.mp4 -f null -
```

The first render can download the Remotion browser. FFmpeg is used only to prepare and validate the web copy. To refresh the poster, export frame 75 in Studio, then resize that still to 1152 pixels wide and save it as WebP with quality 84 in `../public/media/poster.webp`.

When changing the timing, align `../lib/chapters.ts`, `../app/features.tsx` and `../app/tour/transcript.tsx` with the cut, including the chapter controls, direct links, runtime and transcript. Rerun the website tests and rebuild the static site. The title rail runs through the last app shot at 68 seconds, followed by the four-second end card.
