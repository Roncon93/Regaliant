# Upscaling on Linux: DLSS, FSR 3.1, FSR 4 and XeSS

An upscaler draws the game at a lower resolution and builds a picture at your screen's resolution
from several frames. On Linux it is chosen as on Windows: **SETTINGS > PC**, **Anti-Aliasing** for
the upscaler and **Upscaling** for how far below the screen's resolution the game renders.
[Performance](performance.md#frame-rates-at-different-settings) has the measured frame rates.

| Choice | Cards | Needs, in `upscalers` beside `dsport` |
|---|---|---|
| FSR 3.1 | any | `libregaliant_fsr.so` and `libffx_backend_vk_x64.so` (built here) |
| FSR 4 | AMD RX 9000 (tested with Mesa 26.2) | `libregaliant_fsr4.so` (built here) and AMD's `amd_fidelityfx_upscaler_vk.dll` |
| XeSS | any with the features below | `libregaliant_xess.so` (built here) and Intel's `libxess.dll` |
| DLSS (**untested**) | NVIDIA RTX, with NVIDIA's own driver | `libregaliant_dlss.so` (built here on request) and NVIDIA's `libnvidia-ngx-dlss.so.310.9.16` |

The menu lists only what is installed and runs on the card. With none of them the game keeps its
own TAA.

**Nobody has run DLSS here on an NVIDIA card yet.** It was written from NVIDIA's guide on a PC with an
AMD card. If you try it, a report with the game's log helps, whether it works or not.

## Installing

1. Build the libraries, as for [frame generation](linux-frame-generation.md#backend-and-build):
   `python3 scripts/linux-build-framegen.py` (`--bridge-only` when that was built before).
2. For FSR 4 and XeSS, copy AMD's and Intel's file from the `upscalers` folder of Regaliant's
   Windows package into `target/release/upscalers/`, with their license files. They must be the
   ones of this release: another version is refused, and the log says so.
3. For DLSS, read [NVIDIA's license](https://github.com/NVIDIA/DLSS/blob/v310.9.16/LICENSE.txt). If
   you accept it, add `--dlss-accept-nvidia-license` to the command of step 1. It downloads NVIDIA's
   files (about 57 MB) from NVIDIA's DLSS page on GitHub, checks them and builds the library with
   them. Without that option nothing of NVIDIA's is downloaded. The result is for your own PC:
   NVIDIA's files are under NVIDIA's license, and the extra permission in
   [Regaliant's](license.md) names DLSS's Windows files only.

`DS_UPSCALER_DIR` names another folder, `DS_UPSCALER=fsr|fsr4|xess|dlss|off` chooses for one run, and
`DS_UPSCALE_TIMES=1` logs the upscaler's GPU time.

## How it works

`gpu/exec.rs` finds the title's TAA dispatch and gives its inputs to the upscaler instead
(`platform/linux/upscale.rs`). The camera, the jitter, the camera's movement and the cuts come
from the constants the title gives its TAA; a small pass (`upscale_prepare.comp`) fills in the
camera's movement where the title writes no motion vectors, and replaces pixels that are not a
number. Above the render size the title's
last passes are drawn again at the screen's size, as on Windows. An upscaler that fails stops for
the session: the title's TAA goes on, with a note on the screen and the reason in the log.

**FSR 3.1** is AMD's source from the frame generation's SDK, compiled here.

**FSR 4 and XeSS** exist as Windows libraries only. Both do no more than compute and call Vulkan,
so they run inside the game without Wine (`upscale_winlib.hpp`): the file is mapped and linked
as Windows would do it, its Vulkan calls go to the driver, and the Windows and C++ runtime
functions it uses are answered by small ones here (`upscale_wincpp.hpp` has the ones only
XeSS asks for). The files stay unchanged and are used through their public interfaces. They get
no access to files, the registry, the network or other programs. Each file is known by its
SHA-256. A function without an answer ends that call, never the game, and its name is in the log.

**DLSS** has a Linux library of NVIDIA's, so nothing is hosted: `upscale_dlss_bridge.cpp` calls it
through NVIDIA's public interface (NGX), with the same inputs as the others. NVIDIA's driver names
the Vulkan extensions it wants (`upscale_dlss.rs`). The game loads nothing of it without NVIDIA's
driver, and does not use it for another maker's card. As it is untested, a start that ends inside one of
DLSS's calls is counted in `dlss-starts.txt` in the cache folder. After two in a row the game
starts without DLSS and its log says so. It is tried again with other files or another driver, or
when that file is deleted.

What the card's driver must have: for FSR 4 `VK_KHR_cooperative_matrix` and
`VK_EXT_shader_float8` with matrices of 8-bit floats; for XeSS `VK_EXT_mutable_descriptor_type`
and whole-number dot products; for DLSS what it names itself. All are turned on after the pipeline store's identity is made, so
stored pipelines stay valid.

Tested on one PC only, with a Radeon RX 9060 XT; other cards and drivers have not been tried. For DLSS
that PC could only show that the game's side works (with a stand-in for NVIDIA's library) and that
DLSS stays out of the way on an AMD card.

NVIDIA and DLSS are trademarks of NVIDIA Corporation.
