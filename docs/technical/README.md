# Technical notes on the performance work

[Back to the plain-language summary](../performance.md) · [Back to the main page](../../README.md)

These pages describe the work that brought Demon's Souls to a steady 60 fps at 1080p with the Low
preset. They are written for people who build or change Regaliant.

The work is in the earlier renderer (main's renderer in the code), which translates the title's
command buffers as they come. It was done on the Linux port (`linux-support`) with Regaliant 0.1.10
and then merged with the port's version of 0.2.0. Linux draws with this renderer by default (the
native renderer there is opt-in, `DS_RENDERER=native`); Windows draws with the native renderer since
0.2.0, and with this one under `DS_RENDERER=main`. The PC settings (Detail Distance Short, the new
switches) act on the title itself and so apply under either renderer; they were measured under
this one.

- [What changed and why](changes.md): the changes by area, with the measurements that kept them.
- [Switches](switches.md): every environment switch the work added, its values and its default on
  each platform.

## Test machines

| | Linux test PC | Windows test PC |
|---|---|---|
| Processor | AMD Ryzen 5 9600X (6 cores, 12 threads) | Intel Core i9-14900KF (8 performance + 16 efficient cores) |
| Graphics | AMD Radeon RX 9060 XT 16 GB, Mesa RADV | NVIDIA GeForce RTX 4090 |
| Display | 4K TV at 120 Hz, render scale 50% (1920x1080) | 4K monitor at 120 Hz, render scale 75% (2880x1620) |

The Linux test PC also has 32 GB of memory and a Crucial T705 2 TB NVMe SSD, and runs Bazzite 45 in
Steam Game Mode (gamescope) with Linux 7.3.4 and Mesa 26.2.7 (Vulkan 1.4.354). Its processor
reaches its 95 C limit on the walk and runs at about 4.6-4.8 GHz there, below its 5.49 GHz maximum;
with better cooling the same parts may do more.

Both ran the Low preset's other settings, the 60 fps limit, fullscreen and no upscaler
or frame generation. The Windows test PC renders more pixels than the goal's 1080p.

## How it was measured

Every result in these pages comes from the same automated test, the *benchmark walk*:

1. The game starts from a fixed save with the player standing at the start of the route. The title
   screen and menus are pressed through automatically (`--relay-continue`).
2. The player stands until the frame rate settles (two three-second spans within 0.7 fps of each
   other, at most 25 s), so shader preparation and streaming at load do not count.
3. For 20 s the player walks forward and turns the camera for half a second every 4 s, so new parts
   of the level stream in, as they do in play. On the Linux test PC the route crosses the palace
   valley, the busiest view near the start of the game (about 5,000 draws a frame).
4. The run ends itself and writes one line: the average frame rate, the *1% low* (the frame rate at
   the 99th-percentile frame time, from the present calls' times), and frames over 33 and 50 ms.

The switches are `DS_RELAY_IDLE=25:20` (settle at most 25 s, measure 20 s) and `DS_RELAY_WALK=1`,
with `--relay-continue --run-seconds 180` on the command line. The result is in the log ("relay
idle fps") and in `idle-fps.txt` in the run folder.

A change was kept only when it measured better in **both** the average and the 1% low. Results
within run-to-run noise were run three times each, interleaved with the build they were compared
against, and the three-run average decided. Changes that measured worse, or level, were taken out;
this release leaves out the switches of those experiments. Walks that ended in a death or never left
the loading screen were not counted.

Code comments cite their measurements by the tag of the test build: `P` and a number for builds on
the Linux test PC, `D` and two characters for the Windows test PC, and `um-` for builds of a branch
whose work is folded into this one. The benchmark spot or save point in those comments is this
walk's starting point.

## Results

Builds with the settings this release ships, on the test route (averages of three or more walks):

| | Average fps | 1% low |
|---|---|---|
| Linux, early December (before most of this work) | 58.0 | 41.2 |
| Linux, this release, Detail Distance Short (the Low preset) | 60.0 | 58.8 |
| Windows, early December | 54.4 | 28.0 |
| Windows, test builds of 8 December (this release's Windows defaults) | 59.8 | 56.2 |

The Linux figure is five walks of this release's own Linux build (15 December), with the fix of
the pending clears ([changes](changes.md#fixes-found-along-the-way)). The same build before that fix
did 60.0 / 58.5 the day before, and so did the same work before the port's 0.2.0 was merged.
[Frame rates at different settings](../performance.md#frame-rates-at-different-settings) has the
other presets, resolutions, upscalers, frame generation and no limit: two walks each in two places,
in two rounds, with the shaders made in a walk before them (frame generation without the limit: one
walk each). `DS_RELAY_WALK=1` with the presets' settings, Render Scale 50, 67 and 100% of a 4K
screen; frames shown are the presents. Full 4K in the upscaler table uses the title's own TAA, the
step an upscaler replaces; the preset tables have Anti-Aliasing off. Six walks without the limit in
which another process was busy were run again and left out.

The Windows figures are three walks of the 8 December test build, before Detail Distance Short
existed and before 0.2.0. This release carries the same Windows defaults for the earlier renderer
(`DS_RENDERER=main` on Windows since 0.2.0), on a tree assembled from the Linux line afterwards;
its Windows build compiles, but it was not walked on the Windows test PC again.

The Linux route's frame rate is capped at 60 (59.94): at the cap the 1% low shows how evenly the
frames are paced. On Linux each finished frame stays on the screen for exactly two refreshes of the
120 Hz display in 99.5-100% of frames with Detail Distance on Short.

A second place was measured on Linux: the Nexus hall, where 13 torches and candles cast shadows at
once. Facing it the earlier builds ran about 52 fps (1% low 46), and a walk into it 59.1 / 47.6.
With Detail Distance Short's torch shadow scale ([changes](changes.md#detail-distance-short)) the
hall holds 60.0 / 59.2 and the walk 60.0 / 59.0 on the test build (three runs each). This release's
own build walks into the hall at 59.9 / 56.3, against 60.0 / 58.2 without the pending-clear fix in
the same hour (three runs each): the fix costs about 2 in the 1% low there, and nothing that showed
in the valley.

## The two renderers, and 0.2.0's own versions of this work

0.2.0 brought the native renderer and, beside it, its own answers to some of the questions this
work answers. Where both exist, the one that measured better is kept.

**Which renderer Linux uses.** The native renderer was walked on the Linux test PC (the same walk,
its shader preparation made first: 6 minutes, 2.3 GB). It needs to import the game's memory into
the graphics card as host memory. The Linux port shares that memory between views as memfd
memory, which only NVIDIA's driver imports: the amdgpu driver refuses every import, and RADV
(Mesa 26.2.7) then ends the process in its own clean-up, a null read in `radv_alloc_memory`, in the
first seconds of play. With the imports refused before the driver is asked
(`DS_NATIVE_IMPORT_FAIL=1`) the native renderer ran 17.9 and 19.0 fps on the walk, spending 30-37
ms of each frame on uploads, and 17.4 on this release's build, which refuses them by default; with its imports off altogether (`DS_NATIVE_ALONE_IMPORTS=0`) 8.1 and
8.9 fps. The earlier renderer holds 60.0 / 58.5 there. Linux therefore keeps the earlier renderer
by default, and without an NVIDIA card this release refuses the native renderer's imports up front
(`DS_NATIVE_IMPORT_FAIL=1` by default), so choosing it no longer crashes.

**Idle job workers.** 0.2.0 wakes the title's sleeping job workers through slots (`DS_JOB_WAKE`);
this work has them sleep on a futex that a worker starting a job kicks (`DS_JOB_KICK`, Linux AMD).
Three interleaved walks each on this release's build: the kick 60.0 / 58.9, 60.0 / 57.9 and
60.0 / 58.1 (average 60.0 / 58.3), the slot wakes 60.0 / 58.2, 60.0 / 59.0 and 57.6 / 38.3, a walk
with eight frames over 33 ms and the longest 235 ms (average 59.2 / 51.8). The kick stays the Linux AMD default; the slot wakes stay
everywhere else.

**Windows** was not compared: the native renderer is Windows' default since 0.2.0, and the earlier
renderer with this work is `DS_RENDERER=main`. The Windows test PC was not used for this release.
