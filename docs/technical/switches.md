# Switches added by the performance work

[Back to the technical pages](README.md)

Each switch is an environment variable (`DS_` and a name) that Regaliant reads once, when it first
needs it. Most players never need any of them: the defaults below are what ships, and where a
default depends on the platform, the GPU or the processor, the table says so. A value set in the
environment, or in the player's `diagnostics.txt` (the environment wins over the file), always wins
over a default.

In the Default column:

- **Linux AMD**: Linux with an AMD GPU. Some of these defaults are set at startup when the machine's
  graphics are AMD's only (no NVIDIA card; most of them in `LINUX_AMD_DEFAULTS` in
  `crates/runtime/src/linux_main.rs`), the others once the Vulkan device in use is AMD's
  (`crates/runtime/src/gpu/vk/mod.rs`).
- **NVIDIA Windows**: Windows with an NVIDIA Vulkan device.
- **12+ cores**: the graphics command processor has a physical core of its own (`DS_GFX_OWN_CORE`
  below). That is the default on Windows with 12 or more physical cores in the front end's CPU set
  (one last-level-cache group, on processors that have several); on Linux only when that switch is
  `1`. **Windows, 12+ cores** needs Windows as well.
- **on** / **off**: the switch's `1` / `0`.

## Command processing and parallel recording

The command processors (CPs) read the title's GPU command packets and record Vulkan work, one per
guest queue. Runs of graphics commands without synchronization between them are split into chunks
that parallel worker threads record. The graphics CP may also record ahead past a parallel run or a
label wait that is not settled yet; the batches it records there are *held* until it is.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_PAR_AFFINE` | `0`, `1` | Linux AMD: 1; else 0 | A run's chunk i goes to worker i when that worker is idle, so each worker records the same parts of every frame and its caches stay warm. |
| `DS_PAR_CHUNK_MIN` | commands; `0` | Windows, 12+ cores: 24; else 0 | The fewest commands in a chunk when the graphics queue's runs are split (a run over the split threshold still gets two chunks at least). 0 or 1: a third of the split threshold. |
| `DS_PAR_COMPUTE_SERIAL` | compute queue ids in hex, comma-separated (e.g. `20`) | Linux AMD: `20`; else none | The listed compute queues record every run on their own CP's thread, without parallel workers. |
| `DS_PAR_MAKE_ASIDE` | `0`, `1` | on | A CP's missing parallel workers are made by a helper thread; until they are ready its runs use the workers it has, or the CP records alone, instead of waiting for them. |
| `DS_PAR_WAKE` | `0`, `1` | Linux AMD: 1; 12+ cores: 1; else 0 | Threads waiting in a parallel run are woken directly by the thread they wait for. 0: one mutex and condition variable per run, every change waking all its waiters. |
| `DS_PAR_WAKE_EACH` | `0`, `1` | on | Each worker sleeps on a word of its own and a run wakes only the workers it gives chunks to. 0: one shared word that wakes every sleeping worker. |
| `DS_PAR_WHOLE_CAP` | `0`, `1` | on | When a whole graphics run goes to the workers, it is cut into as many chunks as there are workers. 0: the CP is counted as a recorder too, so one worker records two chunks. |
| `DS_WORKER_WARM` | `0`, `1` (Linux) | Linux AMD: 1; else 0 | A parallel worker builds its per-thread memos (image lookups, shader plan records) when its thread starts rather than in its first chunk. |
| `DS_IDLE_SPLIT` | commands; `0` never | Linux: 16; else 0 | When the GPU has finished every batch the graphics queue submitted, the batch being recorded is submitted early once it holds this many commands, so the GPU starts on it while the rest is recorded. |
| `DS_PROMISE_FIRST` | `0`, `1` | Linux AMD: 1; else 0 | A graphics-queue label wait that an unfinished batch's promised write satisfies takes that promise before reading the label, so the CP does not wait on the CPU for the writer; a run's planning ends the run at such a wait. |
| `DS_HELD_STORAGE` | `0`, `1`, `2` | Linux AMD: 1; else 0 | Held batches bind a storage image from the thread's memo without stopping, when the memo has that image alone at its address. 1: past parallel runs; 2: past label waits too. |
| `DS_CP_WRITE_NARROW` | `0`, `1` | on | A CP write (such as a queue's fence label) whose import window could not be imported has its own 16 KiB imported alone, so the GPU performs the write in order. 0: the CPU writes it after its batch. |
| `DS_EFFECT_ORDER_WRITES` | `0`, `1` | on | GPU-performed CP writes wait only for the deferred CPU effects that write guest memory. 0: they wait for every deferred effect, such as the flip's commit. |
| `DS_LOG_CLONE` | `0`, `1` | Windows: on; else off | A batch's written ranges enter a write log as one copy of their union when the batch has none there yet, instead of one ordered insertion per range: a cheaper commit for each parallel chunk. |

## Submission and batch fusion

Recorded batches reach the GPU's main queue through a submission thread, which can fuse batches
that follow each other into one submission. Fewer submissions mean fewer gaps on the GPU between
them.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_FUSE_SEGMENTS` | `0`, `1` | Windows, 12+ cores: on; else off | A group of batches the submission thread takes together is fused up to the first batch fusion refuses, and that batch starts the next group. Off: one refused batch sends the whole group as separate submissions. |
| `DS_FUSE_SLICE` | `<commands>[:<in flight>]`; `0` off | Linux AMD: `64:2`; else off | While the main queue has at most `<in flight>` submissions in flight (1 if not given), a fused group is cut after the batch that brings it past `<commands>` commands, and the rest goes as the next group, so the GPU can start sooner. |
| `DS_DEFER_HELD` | `0`, `1` | Windows, 12+ cores: on; else off | Held batches record into deferred command lists like other batches, instead of through the driver, so they can be fused with the batches around them. |
| `DS_GROUP_HOST` | `0`, `1` | Windows, 12+ cores: on; else off | In a fused group only the last batch keeps its closing barrier to the host; the group's submission signals that batch alone. |
| `DS_SUBMIT_HOLD` | `<depth>:<us>[:s]`; `0:0` off | Windows, 12+ cores: `3:300:s`; else off | While the main queue has at least `<depth>` batches in flight (submissions, with `:s`), the submission thread holds the batches queued for it for up to `<us>` microseconds, so that the ones that follow are fused with them. |
| `DS_SUBMIT_URGENT` | `0`, `1` | Windows, 12+ cores: on; else off | A main-queue batch with completion actions or GPU label writes is urgent: the submission thread does not hold it, and its fused group ends with it so that later batches do not delay its signal. |

## Draws whose indirect records the GPU writes

Indirect draws read their arguments from records in memory that GPU work may still be writing.
Without these switches the CP waits for that work and reads the records on the CPU.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_GPU_MDI` | `0`, `1` | NVIDIA Windows: on; Linux AMD: 1; else off | Indexed multi-draws whose records GPU work still writes are drawn with the GPU reading the records. The two switches below need it on. |
| `DS_GPU_DI` | `0`, `1` | Linux AMD: 1; else 0 | The same for non-indexed indirect draws (DRAW_INDIRECT), and a parallel run's planning leaves such records to the GPU instead of waiting for them. Only with `DS_GPU_MDI` on. |
| `DS_GPU_DII` | `0`, `1` | Linux AMD: 1; Windows, 12+ cores: on; else off | A parallel run's planning leaves the indexed indirect records (DRAW_INDEX_INDIRECT) that the GPU may read to the GPU, instead of waiting for the work that writes every record of the run. Only with `DS_GPU_MDI` on. |

## Draw recording: memos and lookups

Each draw looks up its images, syncs the guest memory its shaders read and prepares a shader plan.
Per-thread memos answer most of those without the shared caches' locks.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_ATTACH_MEMO` | `0`, `1` | on | The per-thread attachment and GPU-written-base memos stay valid while the title streams textures in and out; only a change of the GPU-written images empties them. 0: emptied with every image added or removed. |
| `DS_STORAGE_MEMO` | `0`, `1` | on | Storage-image bindings are answered from the thread's memo, without the image cache's lock, when the memo holds them. 0: every such binding takes the lock. |
| `DS_IMG_FRONT` | power of two, 64-65536; `0` none | 1024 | Slots of the small front cache each thread keeps before its image key and view memos. |
| `DS_SHARED_KEYS` | power of two, 256-65536; `0` none | 4096 | Slots of a lock-free table of the texture keys any thread has resolved; a thread whose own memo misses looks there before taking the image cache's lock. |
| `DS_CLEAN_SLOTS` | power of two, 64-65536 | 512 | Slots of the clean-page memo (one per page, direct-mapped) that answers the stage-read syncs. |
| `DS_TEX_OWN` | `0`, `1` | on | The texture sync's memo is not emptied by the recording thread's own writes; a range it holds is checked against the batch's pending writes instead. |
| `DS_SYNC_FUSE` | `0`, `1` | on | A draw's two shader stages have their reads synced in one call instead of one call each. |
| `DS_LEAN_KEEP` | `0`, `1` | on | The lean shader-plan path keeps plans in a map beside its direct-mapped slots, tries again after a template miss, and keeps its templates when shaders are registered. 0: the path as it was before. |
| `DS_LEAN_TABLES` | `0`, `1` | on | Shader plans with image tables (texture descriptors behind a pointer or a buffer descriptor) go through the lean path instead of the full one. |

## Front end 2: guest memory checks and copies

Front end 2 keeps a mirror of guest memory in video memory. Before a batch runs, its checks find
the pages the CPU changed and copy them into the mirror. Pages that stay unwritten are *armed*
(watched for writes), so that later checks can skip them.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_FE2_ARM_QUIET` | flips, 1-240 | 30 | Flips a page must stay unwritten before it is armed the first time; the wait doubles at each later arming level. |
| `DS_FE2_ARM_USES` | epochs, 1-8 | 8 | Clean epochs a word needs since its last write before its pages are armed. |
| `DS_FE2_CPU_VALID` | `0`, `1` | on | A page the CPU copies into the mirror's staging counts as current from the generation taken before the copy, so later checks do not copy it again. 0: such pages are never marked current. |
| `DS_FE2_DEDUP` | bits: `1`, `2` | 12+ cores: 3; else 0 | Filters a batch's copies into the mirror when its prologue ends. 1: pages that an earlier part of the same parallel run also copies are left out; 2: pages already current in the mirror are left out. |
| `DS_FE2_LEAN` | bits: `1`, `2`, `4`, `8` | Linux AMD: 15; else 0 | Cuts shared cache-line traffic in the checks. 1: counters kept per thread; 2: no use counts where nothing reads them; 4: takes in flight kept in slots read without a lock; 8: quiet takes counted per thread. |
| `DS_FE2_XQ` | `<MiB>` or `<MiB>:1`; `0` off | Windows, 12+ cores: `8:1`; else off | An upload into the mirror of at least this many MiB goes on the copy queue, starting when its batch is submitted, instead of in the batch's prologue on the main queue (when no unfinished batch writes those pages). `:1`: parallel runs' chunks too. The bad texture-streaming bursts were one batch copying 81-111 MiB this way on the main queue. |
| `DS_QUIET_TAKES` | `0`, `1` (Linux) | Linux AMD: on; else off | A take of a range none of whose pages was flagged since its last take answers "nothing written" at once, without the copy cache's lock. No effect on Windows. |
| `DS_UPK` | `0`, `1` | Linux: on; else off | The uploads into the mirror in a batch's prologue are recorded as one dispatch of a copy kernel instead of buffer-copy regions (which RADV runs one after another on its command processor). Copies the kernel cannot take stay copies. |

## Forwarded copies

The title fills its per-view constant blocks with a small compute kernel that copies words the CPU
wrote. The CP knows the result when it records the copy, so later reads take those words
(*forwarded*) instead of waiting for the copy to run on the GPU.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_COPY_RING` | `0`, `1` | Linux AMD: 1; else 0 | The record of recent copy-kernel dispatches (kept for diagnostics) is written to a lock-free ring instead of a locked list. |
| `DS_COPY_SKIP` | `0`, `1` | Linux AMD: on; else off | The graphics CP leaves out a copy-kernel dispatch whose words guest memory already holds, when nothing earlier still has to write its destination. |
| `DS_FORWARD_COMPUTE` | `0`, `1` | Linux AMD: 1; else 0 | A compute queue's stage read does not wait for another queue's batch when that batch is a submitted copy whose words memory already holds. |
| `DS_FORWARD_SHARED` | `0`, `1` | Linux AMD: on; else off | The readers of forwarded copies share one copy of the forwarding entries per change, instead of each thread making its own. |

## Mirror backing and the GPU page table

The mirror is sparse: its pages are bound to video memory when they are first used, and cold ones
are unbound again when memory runs short. The GPU's guest page table maps guest pages to device
addresses for shaders that resolve their loads on the GPU.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_BACK_AHEAD` | granules, 1-256 | 4 | When a recording thread binds the granule right after one already bound (a region growing in order), a helper thread binds this many granules further ahead. |
| `DS_BACK_MAPS` | MiB; `0` off | Windows, 12+ cores: 64; else 0 | A new direct mapping of guest memory of this size or more has its mirror pages bound ahead by the helper thread, before its first use. |
| `DS_COALESCE_SPARSE` | `0`, `1` | Windows: on; else off (on Linux `DS_LINUX_COALESCE_SPARSE=1` also turns it on) | The mirror's sparse binds of neighbouring pages are merged into one entry per contiguous range instead of one per 64 KiB page. NVIDIA's cost is per entry: a fresh 120 MiB mapping's 1,920 pages bound in 3.7 ms instead of ~13. |
| `DS_MARK_BLOCK_ZERO` | `0`, `1` | Linux AMD: on; else off | The write-mark maps' blocks of video memory are zeroed whole, once, when their first page is bound, rather than page by page as each is bound. |
| `DS_MIRROR_SPARES` | 1-8 | Linux AMD: 2; else 1 | Spare mirror blocks kept made. Past one, a thread of their own tops them up as they are taken, rather than the CP that took the last one making the next. |
| `DS_ROOMY_MIB` | MiB | 16384 (16 GiB) | Spare video memory that counts as room: with this much free past the process's use, the cold sweep leaves cold mirror pages bound. |
| `DS_UNBIND_PIECE` | words; `0` one call | Windows: 16; else 0 | The cold sweep unbinds in pieces of this many words (16 are about 50 MiB), spaced apart, instead of all in one call. |
| `DS_BIND_QUEUE` | `0` off, `2` (a test) | Linux: on; else off | The mirror's binds of new pages go to a queue of a sparse-binding-only family, beside the main queue, when the device has one. 2, where it has none: a third queue of the graphics family. |
| `DS_PT_RING` | `0`, `1` | Linux AMD: on; else off | Page table updates go through one host ring with command buffers and fences kept for reuse, instead of a staging buffer, command buffer and fence for each update. |
| `DS_PT_SPARES` | `0`, `1` | on | A page table update's staging buffer, command buffer and fence are kept once it finishes and reused by a later update, instead of each update making and freeing its own. |

## Guest memory imports

Guest memory is imported into Vulkan in windows (16 MiB at most), so the GPU can read it where it
is.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_IMPORT_AHEAD` | MiB; `0` off | Windows, 12+ cores: 64; else 0 | A direct mapping of at least this size is imported window by window by helper threads as the title makes it, so its first use finds the imports made. |
| `DS_IMPORT_AHEAD_THREADS` | 1-16 | 4 | Sub-setting of `DS_IMPORT_AHEAD`: its helper threads. |
| `DS_IMPORT_PREFAULT` | `0`-`3` (Windows) | Windows, 12+ cores: 3; else 0 | Sub-setting of `DS_IMPORT_AHEAD`: before importing a window ahead, the helper faults its pages in outside the driver's call (1: by locking them; 3: by reading them). 2 only counts the window's pages in the working set. |
| `DS_IMPORT_RUN_CACHED` | `0`, `1` | Linux AMD: on; else off | Import lookups take mapping runs from the readable-run caches instead of the mapping table, which the title holds through each of its mapping changes. |
| `DS_FAILED_RANGED` | `0`, `1` | Linux AMD: on; else off | A window whose import failed stays failed until its own range is remapped. Off: any mapping change sends every failed window back to an import try. |
| `DS_FAILED_WINDOWS` | `0`, `1` (Linux) | Linux with driver-owned guest memory: on; else off | A failed window asked for again under the same mappings within 2 s fails at once, before the import's lookups; the caller falls back as on a refusal. |
| `DS_WRITTEN_PIECES` | `0`, `1` | Windows, 12+ cores: on; else off | A written range that listed import windows already cover in pieces counts as imported; only a gap is imported, up to the next listed window. Before, each such range asked for one import over all of it (~5 ms of driver time each, the GPU idle, on Windows). |

## Linux: guest memory and the program's pages

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_LINUX_DMABUF` | `0`, `1` | Linux without an NVIDIA card: 1; else 0 | Guest memory sections are backed by driver-owned dma-buf memory, which RADV imports without userptr. With an NVIDIA card the sections are shared memory imported as host memory. Set to 0 at startup if the allocator cannot be made. |
| `DS_DMABUF_SPARES` | 0-8 | 2 | Spare 256 MiB dma-buf chunks a thread keeps made with their pages in place, so a new chunk does not cost the mapping thread the allocation and zeroing. |
| `DS_VMA_REJOIN` | `0`, `1` | Linux AMD: 1; else 0 | A thread rejoins the kernel's pieces of guest memory mappings, cut by protection changes, in 2 MiB blocks once they are quiet, so mapping changes do not slow down as pieces pile up. Needs driver-owned guest memory and Linux 6.11 or later. |
| `DS_VMA_REJOIN_BLOCKS` | blocks | 64 | Sub-setting of `DS_VMA_REJOIN`: the most blocks rejoined every 250 ms. |
| `DS_VMA_REJOIN_QUIET_MS` | milliseconds | 2000 | Sub-setting of `DS_VMA_REJOIN`: how long a block must go without a protection change before it is rejoined. |
| `DS_LINUX_KERNEL_WRITE_WATCH` | `0` off | on where the kernel offers it (Linux 6.7 or later) | Write-watched allocations use the kernel's write tracking (userfaultfd asynchronous write-protect and PAGEMAP_SCAN), so watched pages stay importable by the GPU. 0: the mprotect emulation. |
| `DS_ARM_GRANULE` | pages, a power of two up to 64 | 16 | Pages a write fault makes writable at once: the armed pages of the faulting page's aligned granule, so a buffer written in order faults once per granule. The granule's other pages count as written. |
| `DS_WRITE_FAULT_RANGED` | `0`, `1` | Linux AMD: on; else off | A direct write fault during a guest mapping change is turned away only when its granule overlaps the change's range. Off: every fault during any change goes through the fault service thread. |
| `DS_HUGE_TEXT` | `0`, `1` | Linux AMD: on; else off | The program's code is copied at startup onto 2 MiB pages and moved over its file mapping at the same addresses, so instruction fetches need fewer TLB entries. |
| `DS_HUGE_BSS` | `0`, `1` | Linux AMD: on; else off | The program's zero-filled statics (lookup tables read per draw among them) are marked for transparent huge pages before first use. |

## Texture uploads and staging

Texture uploads detile guest data into staging buffers and copy them into images, much of it on
upload helper threads.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_UPLOAD_ASYNC` | 0-16 | 4 | Upload helper threads that take a recording thread's deferred uploads, so the thread keeps recording; batch submissions wait for the jobs' copies. 0: the recording thread runs them itself. |
| `DS_UPLOAD_WAIT` | `0`-`3`, `9` | Windows: 2; else 0 | Which helper uploads a batch's submission waits for. 0: every one pending, also those handed during the wait; 1: those handed before the wait began; 2: those handed before the batch closed; 3: the newest one the batch's own bindings met, and those before it. 9 (diagnosis only; textures may show unfinished data): no waits. |
| `DS_PARTS_ON_CPU` | `0`, `1` | on | A large texture whose written ranges are small is re-uploaded by detiling only those parts on the CPU, off the image cache's lock. 0: the whole texture's size decides. |
| `DS_PART_CHUNKED` | MiB, 1 or more | 8 | Parts of this size or more are hashed in 1 MiB chunks on several threads; smaller ones as one item on one thread. Read once for the whole run. |
| `DS_FIRST_TAKE` | `0`, `1` | on | A texture's first upload with write tracking takes its range's write marks before reading its bytes. |
| `DS_REMAP_CPU_MIB` | MiB; `0` none | Windows: 32; else 0 | A 2D texture of up to this size that is re-uploaded after a mapping change goes to the background and is detiled on the CPU there (`DS_REMAP_ASYNC`), instead of being detiled on the GPU under the image cache's lock on the thread that binds it (2-7 ms there). |
| `DS_ZERO_SRC` | MiB, 0-64; `0` off | 4 | A device-local buffer of zeros that first uploads copy their unmapped mips and layers from, instead of a zero area in their own staging buffer. |
| `DS_STAGING_BAR` | `0`, `1` | Windows: on; Linux AMD: on; else off | Staging buffers go in video memory the CPU writes through the PCIe BAR, when resizable BAR leaves 2 GiB or more of room there; system memory otherwise, or when an allocation fails. |
| `DS_STAGING_SPARE` | `0`, `1` | Linux AMD: on; else on only when the next switch gives a table | Spare staging buffers of 1-32 MiB are made ahead on a thread of their own instead of on the uploading thread. |
| `DS_STAGING_SPARES` | `<MiB>:<n>,...` (classes of 1-32 MiB, e.g. `4:16,8:24`) | Linux AMD: a built-in table (204 MiB); else none | Sub-setting of `DS_STAGING_SPARE`: the spares made per size class, once at the first take, instead of kept topped up. A value that is not a table (such as `0`) keeps them topped up. |
| `DS_POOL_THREADS` | 1-32 | the logical CPUs, at most 8 | Threads, the caller's included, for the data-parallel steps of texture uploads: hashing guest ranges and detiling parts and slices. |

## GPU memory: reservations and image slabs

Every buffer or memory allocation made in play can hold up the GPU's queues or other driver calls.
These switches make such buffers ahead, in the title's boot.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_RING_RESERVE` | 0-256 | Windows: 160; Linux AMD: 128; else 0 | Batch slots' 4 MiB host rings made ahead when the first one is made. |
| `DS_SNAP_RESERVE` | 0-256 | Windows: 80; Linux AMD: 64; else 0 | Batch slots' 4 MiB snapshot segments in system memory made ahead when the first one is made. |
| `DS_UPK_RESERVE` | 0-256 | Linux AMD: 128; else 0 | The 512 KiB lists of the mirror uploads' copy kernel (see Front end 2 above) made ahead when the first one is made. |
| `DS_SLAB_RESERVE` | 1-64 | Windows: slabs worth a fifth of video memory; Linux AMD with 12 GiB or more: three eighths of it; else 1 | Spare image slabs made ahead with the first slab of a memory type. |
| `DS_SLABS` | `0`, `1` | on with 15 GiB or more of device-local memory, a driver that limits its allocations, or `DS_GPU_COMPAT` set; else off | Images take their memory from large slabs, so making one costs no allocation on the recording thread. |
| `DS_SLAB_EVICT` | `0`, `1` | Linux AMD: 0; else on | Eviction is slab-aware and holes in slabs count as used memory. 0: the least recently used textures go whatever their slab, and holes count as free. |

## Presentation

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_PRESENT_COMPUTE` | `0`, `1` (Linux) | Linux AMD: 1; else 0 | Frames are copied into the window and presented from a queue of a compute-only family, beside the main queue's work. Not when ordered async compute has that family. |
| `DS_LINUX_VBLANK_CLOCK` | `0`, `1`, `2` (Linux) | Linux AMD: 2; else 0 | The times the presents were shown (present wait) are fitted to the display's refresh grid, and the title's vblank ticks just after each refresh. 1: always; 2: only while Detail Distance Short fades distant models out. |
| `DS_LATE_FLIP_MARGIN_US` | microseconds, 200-8000 (Linux) | 2000 | With the vblank locked to the display, a flip that is late in a refresh is still presented in it when at least this long remains before the next refresh; otherwise it waits for the next tick. |
| `DS_SCANOUT_RELEASE` | `0`, `1` | on | The buffer shown counts as free once its present (with frame generation, its copy) has read it, not at the next flip, so the title can start its next frame in it sooner. |
| `DS_FG_PACING` | `legacy` (Linux) | the display thread | Frame generation's presents: a thread of their own on the display's refreshes, or inside the flip as at first ([how it works](../linux-frame-generation.md#pacing-and-acceptance)). |
| `DS_FG_FLOW` | 1-4 (Linux) | 2 from 1440 lines up, else 1 | Frame generation's optical flow runs on a picture this many times smaller each way. |

## Threads and scheduling

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_GFX_OWN_CORE` | `0`, `1` | Windows with 12 or more physical cores in the front end's CPU set: on; else off | The graphics CP gets a physical core of its own, which the other front-end threads and the title's threads keep off. 1: on whatever the core count, Linux included. An explicit `DS_GFX_CPUS` replaces it. |
| `DS_HYBRID_SPLIT` | `0` off | 12+ cores on a processor with performance and efficient cores: on; else off | The front end runs on the performance cores, and the title's threads and the upload helpers on the efficient cores. |
| `DS_BG_CPUS` | CPU mask (decimal); `0` anywhere | the efficient cores under the hybrid split; else anywhere | Where the background precompile threads (translations and pipelines) run. A CP waiting for one of their jobs widens that thread's CPUs for the job. |
| `DS_UPLOAD_CPUS` | CPU mask (decimal); `0` anywhere | the efficient cores under the hybrid split; else anywhere | Where the upload helper threads run. |
| `DS_FE_SLICE_US` | microseconds, 100-100000; `0` the kernel's (Linux) | Linux AMD: 200; else 0 | The graphics CP and its parallel workers ask the scheduler for this time slice (Linux 6.12 or later), so that one woken preempts a running thread with a longer slice. |
| `DS_JOB_KICK` | 0-16 (Linux) | Linux AMD: 1; else 0 | The title's idle job workers sleep on a futex, and a worker that starts a job wakes up to this many of them. While it is on, 0.2.0's slot wakes (`DS_JOB_WAKE`) have no sleepers to wake; measured against them on 0.2.0, 60.0 / 58.3 against 59.2 / 51.8 ([renderers](README.md#the-two-renderers-and-020s-own-versions-of-this-work)). |
| `DS_JOB_NICE` | 0-19 (Linux); `0` off | 12 | The title's job worker threads run at this nice value, below the front end's threads at 0. When the variable is set at all, the periodic diagnostics also log the threads' nice values. |

## Shaders, pipelines and translation

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_SG64` | `0`, `1` | Linux AMD: 1; else 0 | Wave64 compute programs run as 64-lane subgroups, each one of the guest's waves, on devices that run such subgroups (AMD RDNA); lockstep mode's workgroup votes and ordering barriers are left out. Set, the translation store keeps a separate store for its value. |
| `DS_SPIRV_IDLE_S` | seconds; `0` keep | 60 | SPIR-V of kept translations unread for this long is dropped from memory once the translation store holds it, and read back from the store when needed. Checked every 10 s. |
| `DS_EARLY_MAX` | count | 2500 | The most pipelines learned in earlier sessions that are queued for the background workers when a session starts. |
| `DS_INLINE_AHEAD` | `0`, `1` | on | A draw that has to make a stored pipeline itself first scans the commands after it and queues their missing pipelines for the background workers, so a run of first uses is made in parallel. |

## Title settings

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_INDEX_CULLING` | `0`, `1` | Linux AMD: 0; else the title's own (on) | The title's per-item index-buffer culling (`doIndexBufferCulling`). 0 turns it off, where it costs more than it saves (AMD GPUs). |

## Older switches with new defaults

These switches existed before this work; only their defaults changed.

| Switch | Values | Default now (before) | What it does |
|---|---|---|---|
| `DS_PAR_WHOLE_RUN` | `0`, `1` | Windows, 12+ cores: on; Linux AMD: on, off with frame generation; else off (off) | Whole synchronization-free graphics runs go to the parallel workers, their first chunk included, while the graphics CP moves on. |
| `DS_PAR_WEIGHT` | number | Windows, 12+ cores: 1000; else 500 (500) | The graphics CP's own chunk of a run against a worker's, in thousandths (1000: the same size). |
| `DS_RECORD_DEFER` | bits | Windows, 12+ cores: 15; Linux AMD: 1; else 5 (5) | Whose batches are recorded into lists that the submission thread replays just before submitting: 1 the graphics CP, 2 the compute CPs, 4 the graphics workers, 8 the compute workers. |
| `DS_GPU_SLOTS_GFX` | number | Linux AMD: 12; else 8 (8) | Batch slots of the graphics queue: batches recorded and not yet finished on the GPU. |
| `DS_BATCH_CS` | `0`, `1` | AMD: 0; else 1 (1) | Compute dispatches batched into one program reading its buffers by device address. Unbatched, each dispatch is bound by descriptor, which ran faster on RADV. |
| `DS_FE2_FOLLOW` | `0`, `1`, `2` | 2 (on, 1) | 2: a take that overlaps others in flight follows them for their pieces and takes only the rest, earlier parts of its own parallel run included. |
| `DS_LINUX_INTERVAL_SHOTS` | `0`, `1` | off (on) | A screenshot every `DS_LINUX_SHOT_SECONDS` while the game runs, for testing. Each one took a core for about half a second, so it is now off unless asked for. |
| `DS_RECORD_TSC` | `0`, `1` | unset: the recording's frequent timers read the invariant TSC, on Windows too (Linux only) | Which timers read the processor's time-stamp counter instead of the system clock. On Windows the system clock's reads were ~1.2% of the graphics CP's time. |
| `DS_NATIVE_IMPORT_FAIL` | `0`, `1` | Linux without an NVIDIA card: 1; else 0 (0, a test switch) | The native renderer's imports of guest memory refused before the driver is asked. Without an NVIDIA card on Linux the driver refuses them anyway and RADV then crashes ([renderers](README.md#the-two-renderers-and-020s-own-versions-of-this-work)). |

## Measurement

These are for the benchmark walk and other tests, not for play.

| Switch | Values | Default | What it does |
|---|---|---|---|
| `DS_RELAY_IDLE` | `<settle s>:<window s>` | off | Test mode (with `--relay-continue`): the save is continued, the player stands until the frame rate settles (at most `<settle s>`), the frame rate over `<window s>` is logged and written to `idle-fps.txt` in the run folder, and the session ends. |
| `DS_RELAY_WALK` | `1` | off | With `DS_RELAY_IDLE`: during the measured window the player walks forward and turns the camera right for half a second every 4 s, so new parts of the level stream in. |
| `DS_HITCH_LATE_MS` | milliseconds; `0` off | 0 | A frame at least this long that is not a hitch is logged as a "late frame" line with a hitch's breakdown, and kept out of the hitch counts. |
| `DS_LIVE_STATS` | `1` | off | `live.txt` in the run folder is rewritten every 0.25 s with the milliseconds since start, the flips and the draws (for the test dashboard). |
