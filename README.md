<p align="center"><img src="assets/regaliant-logo.png" alt="Regaliant" width="560"></p>

> **This is a Linux-focused fork of [SulphurS16/Regaliant](https://github.com/SulphurS16/Regaliant).**
> It adds a native Linux build. The work happens on the `linux-support` branch, which is this fork's default.
> Windows support still comes from the original project, and this fork follows it. For Windows builds, releases and the Discord, see the original repository.
> Please report Linux problems in this fork's issues, not upstream.

Regaliant is an unofficial PC port of Demon's Souls (PS5). It runs the game's own PS5 program from your copy of the game, with no CPU emulation. The PS5's system libraries are reimplemented for the PC, and the game's graphics run on Vulkan. The original project targets Windows. This fork adds a native Linux build.

**You need your own copy of the game.** Regaliant contains no game data, no game code and no keys, and it decrypts nothing. It needs Demon's Souls for PS5 (PPSA01341, or the US release PPSA01342) at version 01.007.000, with its executable and two libraries decrypted. See the [install guide](docs/install.md).

Not affiliated with, endorsed or sponsored by Sony Interactive Entertainment, Bluepoint Games, FromSoftware or any other rights holder. Demon's Souls is a trademark of Sony Interactive Entertainment.

This is an early version. Since 0.2.0 the native renderer draws the game. It works from what the game already knows about each frame instead of translating the PS5's graphics commands one by one.

## Linux

The Linux build is experimental. It runs the game natively on x86-64 Linux, with Vulkan graphics and SDL3 windowing, input and audio. No Wine or Proton is involved. Regaliant builds from source: see the [Linux guide](docs/linux.md) for the build and play commands.

What works:

- Gameplay and resuming saves.
- Fullscreen on fractional-scale displays.
- The full shader-preparation tour.
- Intro movies at their own 30 fps on any refresh rate.
- Optional [FSR3 frame generation](docs/linux-frame-generation.md): about 116 frames a second shown on a 120 Hz screen, at 1080p with the Low preset on the AMD test PC.
- Optional [FSR 3.1, FSR 4 and XeSS upscaling](docs/linux-upscaling.md).
- A steady 60 fps at 1080p with the Low preset on the AMD test PC ([what changed](docs/performance.md)).

Still in progress:

- Frame rate on other hardware: the defaults were tuned on AMD graphics.
- Stutter.
- Graphical glitches: oversized glows, stray geometry, some black textures.
- Audio dropouts in long sessions.

Testing so far has been on one NVIDIA PC and one AMD PC. The AMD test PC, which all the Linux frame rates here come from:

| | Linux test PC |
|---|---|
| Processor | AMD Ryzen 5 9600X (6 cores, 12 threads) |
| Graphics card | AMD Radeon RX 9060 XT, 16 GB |
| Memory | 32 GB |
| Storage | Crucial T705 2 TB NVMe SSD |
| System | Bazzite 45 in Steam Game Mode, Linux kernel 7.3.4 |
| Graphics driver | Mesa RADV 26.2.7 (Vulkan 1.4) |
| Screen | 4K TV at 120 Hz |

Frame rates on that PC, in frames per second with the 60 fps limit on. The 1% low is the frame rate in the slowest moments. *Valley* is a walk through the start of Boletarian Palace with its wide view over the valley. *Nexus* is a walk into the Nexus' main hall with all its torches.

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

In this table the picture is scaled up to the 4K screen by the game itself. [FSR 3.1, FSR 4 and XeSS upscaling](docs/linux-upscaling.md) make a 4K picture much faster than drawing it at full 4K: with the Low preset and the upscaler at Performance, about 57 fps with FSR 3.1 and 51 with FSR 4 or XeSS, against 35 to 37 at full 4K. DLSS on Linux is there to try, but nobody has run it on an NVIDIA card yet. With frame generation on, Low at 1920x1080 shows about 116 frames a second on the 120 Hz screen, with the game itself at 58. At 2560x1440 it shows about 94, with the game at 47; leave it off at 3840x2160. [Performance](docs/performance.md#frame-rates-at-different-settings) has those results and the ones without the frame limit.

The Features, Performance and Known issues sections below describe the Windows build. Not everything there applies to Linux yet.

## Features

- No CPU emulation: the game's own x86-64 code runs directly on your processor.
- A PC tab in the game's own SETTINGS screen. Most settings take effect at once.
- Windowed, borderless or exclusive fullscreen with a choice of monitor, resolution and refresh rate.
- 16:9, 16:10, 21:9 and 32:9 without stretching. A wider screen shows more to the sides, and the HUD can stay in a 16:9 or 21:9 area.
- HDR output through the game's own HDR mode.
- NVIDIA DLSS, AMD FSR and Intel XeSS, fed the game's own motion vectors and jitter: upscaling to your screen's resolution (Quality, Balanced, Performance, Ultra Performance) or anti-aliasing at it (Native AA). DLSS needs NVIDIA's DLSS file, which the launcher can download for you.
- Frame generation: DLSS Frame Generation on RTX 40 and RTX 50 cards (3x and 4x on RTX 50), and FSR Frame Generation on other cards.
- Every language of the game's releases, Thai, Korean and Chinese included.
- Render scale, sharpening, quality presets, geometry detail, texture detail, shadow distance, texture filtering, bloom and vignette.
- A frame rate limit of 30, 60 or uncapped. The game keeps its normal speed at any frame rate.
- A performance overlay with the frame rate, its 1% and 0.1% lows, the frames frame generation adds, and the CPU, GPU and memory use.
- Even frame pacing at any refresh rate, with G-SYNC and FreeSync.
- Keyboard and mouse with raw mouse look, a mouse pointer in menus and prompts for the keys you bound. Every key can be changed in the game.
- Xbox and PlayStation controllers with their own button prompts. A DualSense works directly over USB or Bluetooth, without Steam Input.
- 5.1 and 7.1 sound, and headphone output of the game's 3D sound, also through Windows Sonic or Dolby Atmos for Headphones.
- Trophies as achievements with a pop-up and a list.
- A launcher that checks your game files, sets the display before the game starts, prepares the shaders ahead from the game's files (once, about 20 minutes on a fast PC, longer on others), backs up, restores and imports saves, offers a safe mode, and updates Regaliant when you choose.
- The game can also be one .zar archive, about two thirds of the folder's size and read in place. The launcher makes one from your game folder ([what you trade](docs/install.md#save-disk-space-with-a-zar-archive)).

## Performance

On the main test PC (Ryzen 9 5900X, RTX 4090) at 1440p with the default settings, the game runs at 45 to 60 fps in most places and 35 to 45 in the busiest ones. Frame generation nearly doubles the frames shown. The processor's single-core speed matters most. On Linux the game still draws with the earlier renderer, which this release speeds up: with the Low preset, a walk through the busiest view near the start holds 60 fps with a Ryzen 5 9600X and a Radeon RX 9060 XT; [Performance](docs/performance.md) says what changed to get there.

Shader preparation happens once. The first time you press Play, the launcher compiles the game's shaders from its files: about 20 minutes on a fast PC, longer on others. After that the game starts right away. After a graphics driver update the launcher compiles them again.

## Known issues

- In a window on a 144 or 165 Hz screen the game shows an even 48 or 55 fps. Borderless or fullscreen with G-SYNC or FreeSync, or a 120 Hz screen, gives 60 ([more](docs/settings.md#frame-rate-and-refresh-rate)).
- A level's first arrival and some first effects can still pause briefly.
- Sometimes fog turns the distance or the whole screen black, white or green. Restarting the game clears it.
- A full playthrough has not been tested.
- AMD and Intel graphics cards and HDR screens have not been tested with the native renderer. PCs with 16 GB of memory and 6 or 8 GB cards were simulated on the test PC.
- Online features are not available. The game plays offline.

See [all known issues](docs/known-issues.md). Found a bug? Here is [how to report a bug](docs/report-a-bug.md).

## Roadmap

Goals, roughly in order. They are aims, not promises or dates.

- A steady 60 fps everywhere, the busiest places included, then higher frame rates for high-refresh screens.
- Shorter shader preparation, then none. Shaders get compiled in the background while you play, without stutter.
- Linux (this fork): no graphical glitches, and testing on more hardware.
- Mod support: a mods folder whose files the game loads in place of its own, so mods never change your game files.
- Online play: messages, bloodstains, co-op and invasions through a community server. This is the biggest goal and the furthest off.

## More

- [Install, update and uninstall](docs/install.md)
- [Controls](docs/controls.md)
- [Settings and saves](docs/settings.md)
- [System requirements](docs/requirements.md)
- [How it works](docs/how-it-works.md)
- [Performance: what changed for a steady 60](docs/performance.md) ([technical pages](docs/technical/README.md))
- [Building from source](docs/building.md)
- [License](docs/license.md)

Regaliant is free software under the GNU General Public License version 3 or later, with an additional permission for DLSS and XeSS. See [License](docs/license.md).

Please don't share game files, keys, decrypted files or download links in this project's issues or on the Discord.
