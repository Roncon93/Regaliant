# Smooth 60 fps: what changed

[Back to the main page](../README.md)

This page explains, without technical terms, what was changed so that Demon's Souls holds a steady
60 frames per second at 1080p with the Low preset. The [technical pages](technical/README.md) have
the details and the measurements.

Regaliant has two renderers. The earlier one translates the PS5's drawing commands while the game
runs; the native renderer, new in 0.2.0, prepares its work ahead from the game's files. This work
speeds up the earlier renderer. Linux still draws with it. Windows draws with the native renderer
since 0.2.0, and goes back to the earlier one with a `DS_RENDERER=main` line in `diagnostics.txt`
in the settings folder.

On the Linux test PC both renderers were tried on the same walk. The native renderer ran at about
18 fps there, against 60 for the earlier renderer with this work, because the AMD graphics driver
on Linux cannot share the game's memory the way the native renderer needs. So Linux keeps the
earlier renderer. Windows was not compared.

## The short version

- **Linux** (tested on an AMD Ryzen 5 9600X with an AMD Radeon RX 9060 XT): on the test route the
  game now holds 60 fps, and nearly every frame stays on the screen for the same amount of time, so
  motion looks even. In early December the same route averaged about 58 fps, and its slowest
  moments dropped to about 41 fps.
- **Windows** (tested on an Intel Core i9-14900KF with an NVIDIA GeForce RTX 4090): the same kind
  of route went from about 54 fps, with slowest moments around 28 fps, to about 59.8 fps, with
  slowest moments around 56 fps. These Windows figures come from the test builds made just before
  this release was put together, before the Short setting existed and before 0.2.0, with the
  earlier renderer; the release's own Windows build was not tested on that route again.
- **What you need to do:** choose the **Low** preset in SETTINGS > PC (or set **Detail Distance** to
  **Short**) and keep the 60 fps limit. On Linux nothing else needs setting up: the improvements are
  on by default. On Windows they are in the earlier renderer (see above). The settings change what
  the game itself draws, so they apply with either renderer, but they were measured with the
  earlier one only.

## Frame rates at different settings

All of these come from the Linux test PC (Ryzen 5 9600X, Radeon RX 9060 XT 16 GB, 32 GB of memory,
4K TV at 120 Hz) with this release's own build. Each number is the average of two or more automated
walks of 20 seconds. The *1% low* is the frame rate in the slowest moments: the closer it is to the
average, the smoother the game feels.

- **Valley:** a walk through the start of Boletarian Palace, with the wide view over the
  valley.
- **Nexus:** a walk into the Nexus' main hall, where many torches burn at once.

With the 60 fps limit on, and no frame generation:

| Preset | Resolution | Valley: average | Valley: 1% low | Nexus: average | Nexus: 1% low |
|---|---|---|---|---|---|
| Low | 1920x1080 | **60.0** | 58.8 | **59.9** | 55.8 |
| Low | 2560x1440 | 57.2 | 45.9 | 56.3 | 43.9 |
| Low | 3840x2160 | 37.1 | 30.2 | 35.4 | 29.2 |
| Medium | 1920x1080 | 57.3 | 43.0 | 50.5 | 34.2 |
| Medium | 2560x1440 | 51.8 | 38.0 | 44.5 | 31.1 |
| Medium | 3840x2160 | 34.5 | 27.1 | 30.8 | 24.3 |
| High | 1920x1080 | 56.6 | 40.6 | 50.5 | 34.5 |
| High | 2560x1440 | 50.1 | 35.0 | 44.9 | 31.2 |
| High | 3840x2160 | 33.8 | 25.6 | 30.8 | 24.4 |
| Ultra | 1920x1080 | 56.4 | 40.1 | 51.2 | 34.0 |
| Ultra | 2560x1440 | 50.0 | 36.9 | 44.2 | 30.9 |
| Ultra | 3840x2160 | 33.1 | 26.2 | 30.4 | 24.6 |

Low at 1920x1080 is the setting that holds 60 in both places. Above Low the Nexus is the slower of
the two: only Low's Detail Distance (Short) leaves out the shadows of far torches. Medium, High and Ultra are close to
each other, so the resolution matters more than the choice between them. At 3840x2160 the graphics
card is the limit at every preset.

**No frame limit.** The same walks with the frame rate limit set to uncapped:

| Preset | Resolution | Valley: average | Valley: 1% low | Nexus: average | Nexus: 1% low |
|---|---|---|---|---|---|
| Low | 1920x1080 | **71.4** | 53.5 | **71.4** | 53.4 |
| Low | 2560x1440 | 58.5 | 45.9 | 56.5 | 43.4 |
| Low | 3840x2160 | 37.2 | 31.0 | 35.6 | 29.6 |
| Medium | 1920x1080 | 62.5 | 43.1 | 50.8 | 33.2 |
| Medium | 2560x1440 | 52.4 | 38.9 | 45.7 | 31.6 |
| Medium | 3840x2160 | 34.5 | 26.6 | 31.1 | 25.0 |
| High | 1920x1080 | 59.2 | 40.4 | 52.5 | 35.1 |
| High | 2560x1440 | 50.0 | 36.7 | 45.0 | 31.2 |
| High | 3840x2160 | 33.6 | 26.3 | 31.1 | 24.7 |
| Ultra | 1920x1080 | 60.2 | 40.4 | 50.5 | 33.0 |
| Ultra | 2560x1440 | 49.8 | 35.8 | 45.2 | 31.6 |
| Ultra | 3840x2160 | 33.6 | 26.2 | 30.8 | 24.2 |

The limit mostly holds back Low at 1920x1080. At 2560x1440 and 3840x2160 the graphics card is the
limit, so turning the frame limit off changes almost nothing. In most of these valley walks the
character dies near the end. Where the two walks of a setting differed in that, their averages were
within 2 frames a second.

**Upscaling.** An upscaler draws the game at a lower resolution and builds a 4K picture from several
frames. It is there to make 4K faster, so it is compared with the game drawn at full 4K. On Linux there
are FSR 3.1, FSR 4 (AMD RX 9000 cards) and XeSS, as [optional parts](linux-upscaling.md), and DLSS,
not yet tested on an NVIDIA card. With the Low preset on the 4K screen and no frame limit:

| Setting | Resolution inside | Valley: average | Valley: 1% low | Faster than 4K | Nexus: average | Nexus: 1% low | Faster than 4K |
|---|---|---|---|---|---|---|---|
| **Full 4K, no upscaler** | 3840x2160 | **37.0** | 30.4 | | **34.8** | 28.5 | |
| FSR 3.1 Quality | 2560x1440 | 47.0 | 39.5 | +27% | 46.4 | 36.5 | +34% |
| FSR 3.1 Performance | 1920x1080 | 57.6 | 44.8 | +56% | 57.5 | 42.6 | +65% |
| FSR 3.1 Ultra Performance | 1280x720 | 66.9 | 49.4 | +81% | 68.8 | 49.1 | +98% |
| FSR 4 Quality | 2560x1440 | 43.2 | 35.5 | +17% | 42.6 | 33.7 | +23% |
| FSR 4 Performance | 1920x1080 | 50.8 | 40.4 | +37% | 50.7 | 39.8 | +46% |
| FSR 4 Ultra Performance | 1280x720 | 56.6 | 44.3 | +53% | 58.6 | 44.6 | +69% |
| XeSS Quality | 2560x1440 | 43.2 | 35.5 | +17% | 42.5 | 34.8 | +22% |
| XeSS Performance | 1920x1080 | 51.5 | 41.0 | +39% | 51.5 | 41.2 | +48% |
| XeSS Ultra Performance | 1280x720 | 59.2 | 46.0 | +60% | 60.8 | 45.2 | +75% |

- Every upscaler is faster than full 4K: Quality by 17 to 34%, Performance by 37 to 65%, and Ultra
  Performance by 53 to 98%.
- FSR 3.1 at Performance comes close to 60 with a 4K picture. With FSR 3.1 at Quality the standing
  picture looks nearly the same as full 4K.
- FSR 4 and XeSS draw thin lines and edges more smoothly than FSR 3.1, and take more of the
  graphics card's time: about 3.5 ms a frame against 1.7 ms.
- Drawing at 1920x1080 with no upscaler is faster still (71 frames a second), because the game then
  only stretches the picture to the 4K screen. The upscalers' picture is clearly sharper.
- With frame generation as well, FSR 3.1 at Performance shows about 97 frames a second (the game at
  49), and at Ultra Performance about 114 (the game at 57), with the 60 fps limit on.

**Frame generation.** It adds a made-up frame between each two real ones, so motion looks smoother.
On Linux it uses AMD's FSR 3. At Low and 1920x1080 the TV shows about 116 frames a second, and the
game itself runs at 59. The TV's 120 Hz is the ceiling there: every second frame is a made-up one,
so the game cannot go above 60. It needs a screen faster than 60 Hz: on a 60 Hz screen a game at
60 fps leaves no room for more frames.

- It works best where the game already runs near 60 fps: it takes about a fifth more of the
  graphics card's time and about 1 GB of its memory.
- At 2560x1440 it is a trade: at Low the TV shows about 95 frames a second instead of 57, but the
  game's own rate falls from 57 to 47, so it responds a little more slowly.
- Leave it off at 3840x2160. The graphics card has no time or memory to spare there, so the game's
  own rate falls, and in two of six walks through the valley the game froze once for over two
  seconds.
- The picture is shown a little later (about a hundredth of a second), since a made-up frame needs
  the real one after it.
- When the camera swings very fast right behind the character, edges can smear for a moment.

With no frame limit and no upscaler; one walk each with frame generation:

| Preset | Resolution | Frame generation | Valley: game's own frames | Valley: frames shown | Nexus: game's own frames | Nexus: frames shown |
|---|---|---|---|---|---|---|
| Low | 1920x1080 | Off | 71.4 | 71.4 | 71.4 | 71.4 |
| Low | 1920x1080 | FSR3 2x | 58.8 | 115.3 | 59.1 | 116.5 |
| Low | 2560x1440 | Off | 58.5 | 58.5 | 56.5 | 56.5 |
| Low | 2560x1440 | FSR3 2x | 48.3 | 96.5 | 46.6 | 92.7 |
| Low | 3840x2160 | Off | 37.2 | 37.2 | 35.6 | 35.6 |
| Low | 3840x2160 | FSR3 2x | 30.5 | 61.0 | 27.8 | 55.2 |
| High | 1920x1080 | Off | 59.2 | 59.2 | 52.5 | 52.5 |
| High | 1920x1080 | FSR3 2x | 49.3 | 98.5 | 44.8 | 89.7 |
| High | 2560x1440 | Off | 50.0 | 50.0 | 45.0 | 45.0 |
| High | 2560x1440 | FSR3 2x | 41.7 | 83.3 | 38.8 | 77.5 |

## Why it was slow

A PS5 game talks to the PS5's graphics chip directly, with a long list of drawing commands for
every frame. A PC graphics card does not understand those commands, so Regaliant's earlier
renderer translates them while the game runs. In the busiest places, such as the view over the valley near the start of the
game, one frame holds about 5,000 drawing commands. Translating them was the slowest part, and the
graphics card often sat idle, waiting for the next batch.

## What was changed

**The work is shared between processor cores.** The drawing commands of a frame are now translated
by several cores at once instead of one after another. Each core keeps working on the same part of
the frame every time, so the information it needs is already at hand, and resting cores wake up
faster when there is work. On processors with many cores, one core is kept free for the most
important part of the work.

**Less waiting between the processor and the graphics card.** When the game is still writing the
instructions for a drawing command, the graphics card now reads them itself once they are ready,
instead of the processor stopping to wait for them. Small batches of work are combined before they
are sent, so the graphics card gets fewer, larger jobs.

**Less copying of memory.** The game and the graphics card need the same data. Regaliant now copies
less of it: it skips data the graphics card already has, it checks for changes with less work, and
it prepares the memory it needs during loading instead of in the middle of play, where preparing it
caused short stutters.

**Frames reach the screen on time (Linux).** Regaliant now follows your screen's real refresh
timing and lines up every frame with it. Finished frames also take their own path to the screen,
so they no longer wait behind other graphics work.

**A new Detail Distance choice: Short.** In SETTINGS > PC, Detail Distance now has Standard,
Reduced and Short. Short makes small objects far away fade out sooner, so there is less to draw in
wide views. It also drops the shadows of torches and candles that are far from you; the ones near
you keep their shadows. In the Nexus, where many torches burn at once, this is what keeps the game
at 60 fps (it dropped to about 52 before). The Low preset uses Short. The difference is hard to see
while playing; the trees on the far ridges and far walls lit by a torch are the clearest examples.

**A lighter Low preset.** SETTINGS > PC has new switches for contact shadows, reflections, surface
detail and wind, and Shadow Distance can now be Off. The Low preset turns all of these off, and the
sun's shadows too (torches keep theirs). Every result on this page uses the Low preset. Medium and
higher keep them on.

## Fixes found along the way

- Your character, gates and other movable objects no longer disappear for a single frame, which
  looked like flickering.
- The game no longer slows down after many loading screens in a long session on Linux.
- Opening a menu no longer causes two short stutters.
- With Detail Distance on Reduced, the Dragon God no longer turns into a flat red shape or
  disappears.
- A rare crash while textures were being reloaded is fixed.
- With the frame rate limit off, the menus and splash screens now run at full speed instead of 30.

## Limits

- Each result was measured on one PC per system. Other hardware will give other numbers.
- On Windows, some improvements switch on only on processors with 12 or more cores, the kind they
  were tested on.
- On Linux, the new settings were tuned on an AMD graphics card, and some of them switch on only
  with AMD graphics.
- With Detail Distance on Standard or Reduced, the busiest places can still drop below 60 on the
  Linux test PC.
