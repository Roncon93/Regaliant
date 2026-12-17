# What changed and why

[Back to the technical pages](README.md)

This page goes through the changes by area: the problem each one addressed, what was done, and the
measurement that kept it. "Linux AMD" means Linux with AMD graphics (the Linux test PC);
"Windows, 12+ cores" means Windows with 12 or more physical cores, where the graphics command
processor gets a core of its own (the cores must share one last-level cache, so a processor with
two 8-core chiplets does not count). [Switches](switches.md) lists every switch with its default.

## Where the time went

The game sends the GPU AMD PM4 command packets. Regaliant's command processors read them and record
Vulkan work: one per guest queue, the graphics queue's carrying most of the work. In the busiest
views (the palace valley near the start: ~4,500-5,000 draws a frame, about four times a normal
view) recording the graphics queue took longer than a frame while the GPU waited for it. Most of the
work therefore went into three things:

- recording a frame's commands on several cores, and keeping those cores busy;
- not stopping the recording to wait for the GPU or for memory copies;
- keeping the guest memory the GPU reads up to date with less work.

A frame-time drop that remained after that was in presentation (Linux), not recording.

## Recording on several cores

A run of commands with no synchronization between them is split into chunks that worker threads
record in parallel, each starting from a copy of the register state at its chunk's start
(`gpu/par.rs`). The work here made that path carry more of the frame and wait less:

- **Whole runs on workers** (Windows, 12+ cores; Linux AMD): the graphics command processor hands
  out a run's first chunk as well, and moves on. Windows test PC, five interleaved pairs: 1% low
  50.6 against 48.8, every walk with it above every walk without.
- **Chunk i to worker i** (`DS_PAR_AFFINE`, Linux AMD): each worker sees the same part of every
  frame, so its per-thread caches (image views, descriptor keys, the memory mirror's lookups) are
  warm. **Direct wakes** (`DS_PAR_WAKE`): a waiting worker is woken directly instead of polling.
  **Warm workers** (`DS_WORKER_WARM`, Linux AMD): each worker builds its caches when it starts, not
  on its first chunk in play.
- **Per-worker caches**: image lookups go through small front caches per worker and leaner image
  tables, and storage-image bindings are memoized, so workers stop meeting on the image cache's
  lock (lock waits -73% in the walk on the Linux test PC).
- **A core of its own** (Windows, 12+ cores, `DS_GFX_OWN_CORE`): the graphics command processor
  alone on one performance core, the game's threads and the other command processors off it; on a
  hybrid CPU the game's threads and background shader compiles go to the efficient cores
  (`DS_HYBRID_SPLIT`, `DS_BG_CPUS`). Windows test PC, walking: 53.3 fps against 48-52.
- **Scheduling on Linux**: the command processors ask for a 200 us time slice (`DS_FE_SLICE_US`,
  Linux 6.12's EEVDF), so a woken worker preempts the thread in its way instead of waiting up to
  3 ms; the game's idle job threads sleep on a futex that a starting job wakes (`DS_JOB_KICK`:
  59.65 fps / 1% low 51.95 against 59.53 / 51.53); compute queue 0x20, whose workers do almost
  no GPU work but held the graphics queue for 33-58 ms while they started mid-walk, records on its
  own thread (`DS_PAR_COMPUTE_SERIAL=20`).

## Fewer waits while recording

- **Indirect draws read on the GPU** (`DS_GPU_MDI`, `DS_GPU_DI`, `DS_GPU_DII`): the game's
  compute work writes the records of many indirect draws a frame. Recording such a draw waited for
  that compute work and read the record on the CPU; now the GPU reads it, and a parallel run's
  planning no longer waits for every record in it. Windows test PC: 58.98 fps against 58.70,
  frame time lost over 16.7 ms 454 against 517 ms a walk.
- **Promised labels** (`DS_PROMISE_FIRST`, Linux AMD): a wait for a label that an already
  recorded batch will write is taken from that promise, without waiting for the batch to run.
  **Held storage bindings** (`DS_HELD_STORAGE`, Linux AMD): batches held back for ordering bind
  storage images from a memo instead of stopping. `DS_PROMISE_FIRST` with `DS_GPU_DI` on the
  Linux test PC, six walks each: 59.70 fps / 1% low 52.0 against 59.47 / 51.24.
- **Fewer, larger submissions** (Windows, 12+ cores): each separate submission costs NVIDIA's GPU
  ~25 us, ~107 a frame in the walk. Every recorder's batches go into lists that the submission
  thread replays just before submitting (`DS_RECORD_DEFER=15`), and neighbouring batches are fused
  into fewer submissions (`DS_FUSE_SEGMENTS`, `DS_GROUP_HOST`, `DS_SUBMIT_URGENT`,
  `DS_SUBMIT_HOLD`, `DS_DEFER_HELD`): 57.34 fps (1% low 32.9) against 56.10 (31.1). On Linux AMD fused groups
  are cut at 64 commands with at most two submissions in flight (`DS_FUSE_SLICE`, +0.29 fps).

## The memory mirror and imports

The GPU keeps a copy of the guest memory it reads (*front end 2*, `gpu/fe2.rs`). Pages the CPU
writes are found by write tracking and uploaded before the GPU reads them; quiet pages are
*armed* (write-protected) so a write to them is caught. Much of the per-frame cost was checking
and uploading pages that had not changed.

- **Fewer uploads**: on RADV, uploads into the mirror run as one compute dispatch instead of
  per-region CP DMA copies (`DS_UPK`: 57.2 against 56.8 fps), a copy-kernel dispatch whose words
  the guest has not changed is left out (`DS_COPY_SKIP`, ~39% of them), and the copies are noted
  in a lock-free ring (`DS_COPY_RING`). A take that overlaps another in flight follows it instead
  of taking the same pages again (`DS_FE2_FOLLOW`: 58.48 fps / 1% low 45.1 against 58.21 / 44.0
  on Linux), and on Windows, 12+ cores, a batch's copies leave out pages that a batch queued
  before it already copies (`DS_FE2_DEDUP`: 21% of uploads were such repeats).
- **Big uploads on the copy queue** (Windows, 12+ cores): the walk's bad texture-streaming bursts
  were one batch copying 81-111 MiB into the mirror on the main queue (7-10 ms of GPU time; 14 of
  15 bad walks, none of 15 good ones). Uploads of 8 MiB or more now run on the copy queue from the
  batch's submission (`DS_FE2_XQ`), and a written range that import windows already cover in
  pieces needs no import of its own (`DS_WRITTEN_PIECES`). Together, same-time walks: 7 of 8
  without a death against 4 of 8, 59.67 fps / 1% low 51.9 against 59.55 / 48.7.
- **Cheaper checks** (Linux AMD): the checks avoid shared cache lines (`DS_FE2_LEAN`), unflagged
  ranges are taken without a lock (`DS_QUIET_TAKES`), write-mark blocks are cleared whole
  (`DS_MARK_BLOCK_ZERO`: 1% low +2), and a write fault during one of the game's mapping changes
  waits only when it overlaps the change, instead of every such fault going through one service
  thread (`DS_WRITE_FAULT_RANGED`: 59.26 fps / 1% low 47.2 against 58.84 / 45.9).
- **Imports**: GPU buffers over host memory. A failed import window stays failed until its own
  range changes, and lookups use cached runs of readable pages (`DS_FAILED_RANGED`,
  `DS_IMPORT_RUN_CACHED`, Linux AMD: 59.47 / 49.6 against 59.23 / 47.8). On Windows imports are
  made ahead and prefaulted (`DS_IMPORT_AHEAD`, `DS_IMPORT_PREFAULT`) and unbound in pieces
  (`DS_UNBIND_PIECE`), which removed 130-190 ms stalls, and the mirror's binds merge neighbouring
  pages into one entry (`DS_COALESCE_SPARSE`; NVIDIA's cost is per entry, 1% low +2.9).
- **Guest memory from the GPU driver** (Linux AMD, `DS_LINUX_DMABUF`): on RADV, host-memory
  imports are userptr buffers that the kernel checks again at every submission; with ~1.9 GiB
  imported that cost ~10 ms a submission. Guest memory is now made of the driver's own dma-buf
  chunks, mapped at the guest's addresses (`platform/linux/dmabuf.rs`): an empty submission
  takes 0.03 ms instead of 5.4. The kernel's write watch (userfaultfd write-protect with
  `PAGEMAP_SCAN`, `DS_LINUX_KERNEL_WRITE_WATCH`) keeps watched pages importable.
- **Mapping pieces rejoined** (`DS_VMA_REJOIN`, Linux AMD): every protection change cuts a
  dma-buf mapping for good; a session grew from ~78,000 pieces at one minute to ~217,000 at 12,
  and each of the game's mapping changes from 24-80 us to 270-660 us, until they held everything
  for 130-235 ms of each second. Quiet 2 MiB blocks are mapped again as one piece.

## Memory made ahead, not in play

A new GPU buffer made during play holds the driver's VM lock (Linux AMD) or pages through WDDM while
NVIDIA's queues wait (Windows), for 0.4-4 ms. The buffers a session needs are now made at boot and
reused: command rings and snapshots (`DS_RING_RESERVE`, `DS_SNAP_RESERVE`), image slabs
(`DS_SLABS`, `DS_SLAB_RESERVE`), page-table and staging spares (`DS_PT_RING`, `DS_PT_SPARES`,
`DS_STAGING_SPARES`), the mirror's spare blocks made on their own thread (`DS_MIRROR_SPARES`), and
the copy kernel's lists (`DS_UPK_RESERVE`). On the Linux test PC this cut buffers made in play from
156 to 19 a walk (1% low +1.9).

## Uploads of textures and buffers

- **Staging in video memory** (`DS_STAGING_BAR`, Windows; Linux AMD): with resizable BAR, upload
  staging buffers live in video memory the CPU writes directly (-24 ms of late frames a walk on
  the Windows test PC).
- **A zero source** (`DS_ZERO_SRC`): first uploads were mostly zeros for unmapped mip levels
  (~400 MiB); they now copy from a small zero buffer in video memory (-14% late frame time).
- **Upload waits** (`DS_UPLOAD_WAIT=2`, Windows): a batch's submission waits only for the upload
  jobs handed before it closed, not for those other threads hand meanwhile.
- **Re-uploads in the background** (`DS_REMAP_CPU_MIB`, Windows): a texture of up to 32 MiB whose
  memory the game mapped again is detiled on a helper thread, not under the image cache's lock
  (2-7 ms there before, on a recording thread).
- **Cheaper bookkeeping** (Windows): a parallel chunk's written ranges enter the write logs as one
  copy (`DS_LOG_CLONE`), and the recording's timers read the processor's time-stamp counter
  instead of the system clock (~1.2% of the graphics CP's time).

## Presentation on Linux

With recording fast enough, frames still missed refreshes: the 59.94 fps game timer drifts against
a 120 Hz display, and presents waited behind graphics work.

- **The display's clock** (`DS_LINUX_VBLANK_CLOCK=2`): the game's vblank is driven by the display's
  real refreshes (from present completions), and presents line up with them, so each frame stays
  on screen for exactly two refreshes. Mode 2 does this only with Detail Distance on Short, where
  frames fit; without it the valley's ~17.2 ms frames miss refreshes either way.
- **Presents from a compute queue** (`DS_PRESENT_COMPUTE`): the finished frame is copied to the
  window by a compute queue, so it no longer waits behind the next frame's graphics work. With
  Short: 1% low 58.3 against 54.0.
- **Scanout buffers released** after they leave the screen (`DS_SCANOUT_RELEASE`): +0.3-0.5 fps.

## The Low preset

The PC tab gained switches for the game's own costly effects, each a console variable of the title:
Contact Shadows (`r_contactShadowsEnabled`), Reflections (`r_ssrMaxIterations`), Surface
Displacement (`r_virtualGeometryDisplacement_Enable`), Wind Animation (`r_windSimEnable`), and
Shadow Distance Off (the sun's cascades off; spot shadows stay, or torches light through walls).
The Low preset turns them all off and picks Detail Distance Short; every measurement in these pages
ran with it, at the render scale given in the [test machines](README.md#test-machines) table.

## Detail Distance: Short

SETTINGS > PC > Detail Distance has a third choice, Short, which the Low preset now picks. It forces
shadow LOD 3 (as Reduced does) and turns on the game's own model fade-out override with its start
at 200, so small distant models fade out sooner. In the palace valley draws fell from ~4,550 to
~2,850 a frame; the far ridge-top trees fade out. Reduced no longer forces the view's LOD (that made
the Dragon God a flat red proxy or hid it): it forces the shadows' LOD only (`r_forceShadowLOD`).

Short also scales the spot lights' shadow thresholds by 4 (`titlefix`, four inserted instructions
in the title's light loop; `SHORT_SPOT_SCALE`). The title gives each torch or candle its shadow by
the light's size on screen against two thresholds of the light's own (a full shadow above one,
none below the other, a fade between); scaled, far and small lights lose their shadows first and
near ones keep them, with the title's own fade. In the Nexus hall 13 point lights cast full cube
shadows, 78 shadow views a frame (~6,500 of ~9,400 draws), and the AMD test PC ran 52.2 fps / 1%
low 45.8 facing them. With the scale: 60.0 / 59.2, and the walk from the Nexus into the hall 60.0 /
59.0 instead of 59.1 / 47.6 (three runs each, same hour); the valley route was level (60.0 / 58.9
against 58.4). A scale of 3 held the hall's 1% low at only 53. Turning spot shadows off altogether
(`r_enableSpotShadows`) was as fast but made the whole hall flatter; the title's spot shadow group
filters (`renderOnlySpotShadowGroup*`) turned out to hide the whole view, not only shadows.

## Shaders

- **64-lane subgroups on AMD** (`DS_SG64`): wave64 compute programs run as 64-lane subgroups, so
  the translator leaves out the workgroup votes and barriers that emulated lockstep waves (~22% of
  the GPU's time a frame in the tutorial area on the RX 9060 XT).
- **SPIR-V released when idle** (`DS_SPIRV_IDLE_S`, 60 s): translated SPIR-V kept for pipeline
  creation is dropped after a minute unused and read back from the translation store when needed.
  Twelve loads in one session: host heap 2.8 GB against 3.4-5.4, swap 0 against 2.4 GB.
- **Pipeline store identity** (Linux): present-wait support counts as on wherever the device has
  it, so a run with other presentation switches no longer gives the pipeline store a new identity
  (the next start compiled ~1,700 pipelines again).

## Build

- **Profile-guided builds** on both platforms (`scripts/pgo.ps1`, `scripts/linux-pgo.sh`). Windows
  test PC: 54.4 fps against 51.0 without. A profile trained on older code loses ~1% fps and ~3 in
  the 1% low: train again after changes.
- **Huge pages for the program** (Linux, AMD-only machines, `DS_HUGE_TEXT`, `DS_HUGE_BSS`): the
  code and the zero-filled statics on 2 MiB pages, instruction TLB misses -71%.
- **mimalloc's arena hints off** on Linux (`.cargo/config.toml`), so the host heap stays out of
  the guest's address range.

## Frame generation on Linux

FSR3 2x lowered the game's own rate from 60 to about 19 fps in the valley (1080p Low, AMD test PC,
120 Hz). The flip thread made the generated frame on the main queue, waited for it, showed it,
waited half of the last frame's time, showed the real one, and held the game's display buffer until
the next flip. The half frame it waited included its own earlier waits, so a rate once lowered
stayed low. One-minute walks with quick builds gave, step by step:

| Step | Game's own fps | GPU time a frame |
|---|---|---|
| The flip only submits; a display thread shows the frames; the display buffer is free after its copy | 50.0 | 18.8 ms |
| Optical flow on a half-size picture | 54.2 | 17.1 ms |
| The real and pre-interface pictures kept at 10 bits a channel, not 16 | 57.3 | 15.9 ms |
| The generated picture too | 58.0 | 15.8 ms |

Without frame generation the same walk takes 12.9 ms, so the graphics card is what keeps it from 60.
Level: leaving the game's flips on their own timer, not the display's refreshes. Not taken: optical
flow on a quarter-size picture (58.9 fps), which sees less of small moving things. How it works now:
[frame generation](../linux-frame-generation.md#pacing-and-acceptance).

## Upscaling on Linux

The upscalers take the place of the title's TAA, as on Windows
([how it works](../linux-upscaling.md#how-it-works)). FSR 3.1 is compiled from source. FSR 4 and XeSS
are Windows libraries only; a small loader runs the unchanged files inside the process. On the AMD
test PC, valley walk, Low, 4K screen, 1920x1080 inside:

| | Upscaler's GPU time | Whole frame's GPU time | Average fps |
|---|---|---|---|
| The title's TAA at 3840x2160, no upscaler | | 25.9 ms | 37.0 |
| The title's TAA, shown at 1920x1080 scaled up | | 13.0 ms | 60.0 (the limit) |
| FSR 3.1 | 1.7 ms | 15.8 ms | 56.9 |
| FSR 4 | 3.6 ms | 18.1 ms | 51.2 |
| XeSS | 3.5 ms | 17.9 ms | 51.0 |

What the upscaler does not explain is the title's last passes drawn at 4K and sharper textures.

DLSS has a Linux library of NVIDIA's and is called through it. It has not been run on an NVIDIA card:
there was none to test with.

The title's jitter is in clip space, where y points up, and the upscalers count pixels down the
screen. With the sign wrong, ropes and slanted edges came out wavy. Frame generation had the same
mistake.

One infinitely bright pixel in the title's picture makes FSR 4 give a black frame and XeSS one of the
wrong brightness (a stand-alone test; FSR 3.1 passes over it), so the pass before the upscaler gives
such a pixel the mean of its neighbours.

A watch for one-frame changes over the walks found leaves, a lantern, fire and enemies close to the
camera, and one fault that is not the upscalers': below 60 fps the screen is sometimes black for one
frame about four seconds after a death, as the character is put back. It shows with the title's own
TAA too, and its cause is not known.

## Fixes found along the way

- Long sessions on Linux slowed down: the import list was walked linearly, the mapping table kept
  every past entry, and splitting a memory reservation walked every region. All three are fixed.
- Opening a menu read slow memory under a lock that unmaps wait for: the scan now gives the lock
  up every millisecond (two ~85 ms frames a menu screen before).
- A texture re-upload could race the game's unmap of its memory and crash: the hashes now read
  the guest under the guest-reader lock, each piece checked first, in batches of 512 pieces with a
  hold each (one hold over a whole 360 MiB texture array took 0.35-1.25 s on Windows when a
  mapping change spoiled it, and a 174 ms frame once).
- The buffer shown on screen counts as free once its present has copied it, on Windows too
  (`DS_SCANOUT_RELEASE`): the game starts its next frame in it sooner.
- The character, gates and other movable objects could be missing for a single frame. The title
  clears its depth buffer by filling the buffer's metadata on the graphics queue, and Regaliant
  clears the image when it is next used. A run of commands recorded on several cores applied every
  such pending clear at its start, whichever queue the run belonged to. A compute queue's run
  planned in the ~30 us between the fill and the first draws took the clear into its own batch: the
  graphics queue had none left to apply, so its first ~140 draws were tested against the last
  frame's depth and failed, and the clear came after them. It hit 30 and 38 of ~2,000 frames in two
  walks with Detail Distance on Short, mostly unseen by the average and the 1% low. Now only the
  graphics queue's runs apply pending clears (none of ~2,000 frames failed in each of two walks of
  the route, counted with a sample query per draw). Upstream's renderer has the same code.
- With the frame-rate limit off, the menus over the background movie and the splash screens ran
  at 30 fps; they now run at 60 (movies keep their own rate only with frame generation).

## What did not help

The experiments that measured level or worse were removed from this release, among them: a
deeper flip queue, GPU-side descriptors, several write-marking variants in the shader translator,
commit-ahead and spinning schemes for the parallel workers, and copy-queue texture uploads. A
binary layout optimizer (BOLT) measured level and is not part of the build. The switches of these
experiments are gone with them.
