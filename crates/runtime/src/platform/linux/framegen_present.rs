//! Frame generation at the display's own rate, beside the game. A flip only records and submits:
//! a copy of its picture, then the interpolation between the last picture and this one, both on
//! a compute queue of their own where the device has one (`Ctx::fg_cq`). A second thread waits for
//! them (`finisher`): the copy done, the title may draw into its display buffer again
//! (`videoout::present_read`); the interpolation done, both pictures are queued here. The display
//! thread (`worker`) shows one picture a refresh, in order. FSR interpolates (not extrapolates),
//! so playback trails the real pictures (`lag`).
use super::*;
use std::{collections::VecDeque, io::Write, sync::mpsc};

static START: OnceLock<Instant> = OnceLock::new();
fn ns(at: Instant) -> u64 { at.saturating_duration_since(*START.get_or_init(|| at)).as_nanos() as u64 }
static RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static WAKE: parking_lot::Condvar = parking_lot::Condvar::new();
// published, real presents, generated presents, repeats, pool/queue drops, copy ns, age ns
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
pub fn counters() -> [u64; 7] { STATS.each_ref().map(|x| x.load(Relaxed)) }
pub fn stopped() -> bool { STOP.load(Relaxed) }

/// A flip's own picture and the one between it and the flip before.
struct Pair { real: Image, generated: Image }
impl Drop for Pair {
    fn drop(&mut self) { unsafe { self.real.destroy(); self.generated.destroy(); } }
}
#[derive(Clone)]
struct Frame { pair: Arc<Pair>, at: u64, flip: u64, generated: bool, shot: bool }
// plain: packets in a row without an interpolation (history resets, no TAA): no playback lag then.
// made: how long after its flip an interpolation is done (ns: up at once, down slowly).
struct Queue { frames: VecDeque<Frame>, interval: u64, previous: Option<u64>, paused: bool, plain: u32, made: u64 }
static QUEUE: Mutex<Queue> = Mutex::new(Queue { frames: VecDeque::new(), interval: 33_333_333, previous: None, paused: false, plain: 0, made: 5_000_000 });

/// The pictures kept: the one being made, the one shown, and those between.
const PAIRS: usize = 5;
const PLAIN_RUN: u32 = 3;
fn tick_ns() -> u64 { (1e9 / crate::displayclock::nominal_refresh().clamp(30.0, 240.0)) as u64 }

/// How far playback trails the pictures' own times. The picture between two real ones is known
/// `made` after the second one's flip, half an interval after its own time; the display shows it
/// at its next refresh. A whole number of refreshes, less half of one: the pictures' times fall
/// in the middle between two of the display's slots, so a flip a little early or late changes
/// nothing.
fn lag(interval: u64, made: u64, tick: u64) -> u64 {
    let refreshes = (made + 1_000_000).div_ceil(tick).clamp(1, 12);
    interval.clamp(8_000_000, 100_000_000) / 2 + refreshes * tick - tick / 2
}
/// The picture for a slot: the next one in order once its time has come; of those more than a
/// refresh and a half behind, the newest. Two that came due in one refresh are shown one after
/// the other: playback then runs a refresh later, and has one in hand for the next late one.
fn select(times: impl Iterator<Item = (usize, u64)>, due: u64, last: Option<u64>, tick: u64) -> Option<usize> {
    let (mut next, mut newest): (Option<(usize, u64)>, Option<(usize, u64)>) = (None, None);
    for (i, at) in times {
        if at > due || last.is_some_and(|l| at <= l) { continue; }
        if at + tick + tick / 2 >= due && next.is_none_or(|(_, t)| at < t) { next = Some((i, at)); }
        if newest.is_none_or(|(_, t)| at > t) { newest = Some((i, at)); }
    }
    next.or(newest).map(|(i, _)| i)
}
/// Whether the display has room for pictures between the real ones: not while the game flips at
/// (nearly) every refresh, 60 fps on a 60 Hz screen.
fn room(interval: u64, tick: u64) -> bool {
    static ROOM: AtomicBool = AtomicBool::new(true);
    let room = if ROOM.load(Relaxed) { interval > tick + tick / 10 } else { interval > tick + tick / 4 };
    if ROOM.swap(room, Relaxed) != room {
        note("room", if room { "the display has refreshes to spare: frames are generated" } else { "the game flips at every refresh of the display: real frames alone" });
    }
    room
}

pub fn pause() {
    let mut q = QUEUE.lock(); q.frames.clear(); q.previous = None; q.paused = true;
    WAKE.notify_all();
}
pub fn disable() { STOP.store(true, Relaxed); WAKE.notify_all(); }
pub fn stop() {
    disable();
    let mut t = THREAD.lock();
    if let Some(h) = t.take() {
        let until = Instant::now() + Duration::from_secs(2);
        while !h.is_finished() && Instant::now() < until { std::thread::sleep(Duration::from_millis(10)); }
        if h.is_finished() { let _ = h.join(); }
        else { crate::warn!("adaptive FG presenter still in WSI at shutdown; process-lifetime resources remain pinned"); }
    }
}

/// The copy of the title's picture by a compute kernel (a compute family's queue cannot blit).
struct Copy {
    layout: v::PipelineLayout,
    pipeline: v::Pipeline,
    set: v::DescriptorSet,
    views: [v::ImageView; 2],
}
impl Copy {
    unsafe fn new() -> Result<Copy, String> {
        let d = &ctx().device;
        let e = |e: v::Result| format!("frame copy: {e}");
        unsafe {
            let b = |i, t| v::DescriptorSetLayoutBinding::default().binding(i).descriptor_type(t).descriptor_count(1).stage_flags(v::ShaderStageFlags::COMPUTE);
            let bindings = [b(0, v::DescriptorType::SAMPLED_IMAGE), b(1, v::DescriptorType::STORAGE_IMAGE)];
            let dsls = [d.create_descriptor_set_layout(&v::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None).map_err(e)?];
            let pc = [v::PushConstantRange { stage_flags: v::ShaderStageFlags::COMPUTE, offset: 0, size: 8 }];
            let layout = d.create_pipeline_layout(&v::PipelineLayoutCreateInfo::default().set_layouts(&dsls).push_constant_ranges(&pc), None).map_err(e)?;
            let code = rdna::kernels::present_copy();
            let module = d.create_shader_module(&v::ShaderModuleCreateInfo::default().code(&code), None).map_err(e)?;
            let stage = v::PipelineShaderStageCreateInfo::default().stage(v::ShaderStageFlags::COMPUTE).module(module).name(c"main");
            let pipeline = d.create_compute_pipelines(v::PipelineCache::null(), &[v::ComputePipelineCreateInfo::default().stage(stage).layout(layout)], None).map_err(|(_, x)| e(x));
            d.destroy_shader_module(module, None);
            let sizes = [v::DescriptorPoolSize { ty: v::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1 }, v::DescriptorPoolSize { ty: v::DescriptorType::STORAGE_IMAGE, descriptor_count: 1 }];
            let pool = d.create_descriptor_pool(&v::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None).map_err(e)?;
            let set = d.allocate_descriptor_sets(&v::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&dsls)).map_err(e)?[0];
            Ok(Copy { layout, pipeline: pipeline?[0], set, views: [v::ImageView::null(); 2] })
        }
    }
    /// `src` into `dst`, the sizes the same. The last copy must be done: its views go.
    unsafe fn record(&mut self, cmd: v::CommandBuffer, src: v::Image, format: v::Format, dst: &Image) -> Result<(), String> {
        let d = &ctx().device;
        unsafe {
            for view in std::mem::replace(&mut self.views, [v::ImageView::null(); 2]) {
                if view != v::ImageView::null() { d.destroy_image_view(view, None); }
            }
            for (i, (image, format, usage)) in [(src, format, v::ImageUsageFlags::SAMPLED), (dst.image(), v::Format::from_raw(dst.desc.format as i32), v::ImageUsageFlags::STORAGE)].into_iter().enumerate() {
                let mut u = v::ImageViewUsageCreateInfo::default().usage(usage);
                self.views[i] = d.create_image_view(&v::ImageViewCreateInfo::default().image(image).view_type(v::ImageViewType::TYPE_2D).format(format)
                    .subresource_range(range(v::ImageAspectFlags::COLOR)).push_next(&mut u), None).map_err(|e| format!("frame copy: view of the {}: {e}", ["frame", "copy"][i]))?;
            }
            let info = self.views.map(|image_view| [v::DescriptorImageInfo { sampler: v::Sampler::null(), image_view, image_layout: v::ImageLayout::GENERAL }]);
            let w = |i: usize, t| v::WriteDescriptorSet::default().dst_set(self.set).dst_binding(i as u32).descriptor_type(t).image_info(&info[i]);
            d.update_descriptor_sets(&[w(0, v::DescriptorType::SAMPLED_IMAGE), w(1, v::DescriptorType::STORAGE_IMAGE)], &[]);
            barrier(cmd, src, v::ImageAspectFlags::COLOR, v::ImageLayout::GENERAL, v::ImageLayout::GENERAL);
            general(cmd, dst, true);
            d.cmd_bind_pipeline(cmd, v::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(cmd, v::PipelineBindPoint::COMPUTE, self.layout, 0, &[self.set], &[]);
            let mut pc = [0u8; 8];
            pc[..4].copy_from_slice(&dst.desc.width.to_ne_bytes());
            pc[4..].copy_from_slice(&dst.desc.height.to_ne_bytes());
            d.cmd_push_constants(cmd, self.layout, v::ShaderStageFlags::COMPUTE, 0, &pc);
            let g = rdna::kernels::PRESENT_COPY_LOCAL;
            d.cmd_dispatch(cmd, dst.desc.width.div_ceil(g), dst.desc.height.div_ceil(g), 1);
            general(cmd, dst, false);
        }
        Ok(())
    }
}

/// What the flips record into: one picture in flight at a time (`IN_FLIGHT`).
struct Lane {
    pool: v::CommandPool,
    /// The copy's and the interpolation's, each with its fence. Timestamps: each one's start and
    /// end, then the interpolation's parts (`regaliant_fsrfg_stamps`).
    cmds: [v::CommandBuffer; 2],
    fences: [v::Fence; 2],
    stamps: v::QueryPool,
    copy: Copy,
    pairs: Vec<Arc<Pair>>,
    /// The last picture made (`DS_FG_INPUT_DUMP=1` alone): the dump's previous inputs.
    last: Option<(Arc<Pair>, Option<Arc<Image>>, u64)>,
    jobs: mpsc::Sender<Job>,
}
static LANE: Mutex<Option<Lane>> = Mutex::new(None);
/// Whether the GPU or the finisher still has the last flip's work.
static IN_FLIGHT: Mutex<bool> = Mutex::new(false);
static LANDED: parking_lot::Condvar = parking_lot::Condvar::new();
/// The flip whose picture is being copied (0: none).
static COPYING: AtomicU64 = AtomicU64::new(0);
pub fn copying(flip: u64) -> bool { flip != 0 && COPYING.load(Relaxed) == flip }

struct Dump { rows: Vec<Readback>, n: u64, params: Params, id: u64, previous: u64, constants: FrameConstants }
struct Job {
    pair: Arc<Pair>,
    at: Instant,
    flip: u64,
    fences: [v::Fence; 2],
    stamps: v::QueryPool,
    /// The interpolation's inputs, kept until it is done (None: the copy alone), and whether the
    /// history was reset: no picture between then.
    made: Option<(Ready, bool)>,
    shot: bool,
    dump: Option<Dump>,
}
// SAFETY: a `Readback`'s mapping is read by the finisher alone.
unsafe impl Send for Job {}

impl Lane {
    unsafe fn new() -> Result<Lane, String> {
        let c = ctx();
        let d = &c.device;
        let e = |e: v::Result| e.to_string();
        unsafe {
            let family = match (&c.fg_cq, &c.present_cq) { (Some(_), Some((f, _))) => *f, _ => c.queue_family };
            let pool = d.create_command_pool(&v::CommandPoolCreateInfo::default().queue_family_index(family)
                .flags(v::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None).map_err(e)?;
            let cmds = d.allocate_command_buffers(&v::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(2)).map_err(e)?;
            let fence = || d.create_fence(&v::FenceCreateInfo::default(), None).map_err(e);
            let stamps = d.create_query_pool(&v::QueryPoolCreateInfo::default().query_type(v::QueryType::TIMESTAMP).query_count(6), None).map_err(e)?;
            let (jobs, rx) = mpsc::channel();
            std::thread::Builder::new().name("fg-done".into()).spawn(move || finisher(rx)).map_err(|e| e.to_string())?;
            crate::info!("FG display thread: frames made on {}, shown one a refresh in order (DS_FG_PACING=legacy: inside the flip)",
                if c.fg_cq.is_some() { format!("a queue of compute family {family}, beside the game's") } else { "the main queue, after the game's work".into() });
            Ok(Lane { pool, cmds: [cmds[0], cmds[1]], fences: [fence()?, fence()?], stamps, copy: Copy::new()?, pairs: Vec::new(), last: None, jobs })
        }
    }
    /// Pictures no one holds: the presenter waits for its own copy, the finisher for the fences.
    fn pair(&mut self, size: (u32, u32), picture: v::Format) -> Result<Option<Arc<Pair>>, String> {
        let fits = |p: &Arc<Pair>| (p.real.desc.width, p.real.desc.height, p.real.desc.format) == (size.0, size.1, picture.as_raw() as u32);
        self.pairs.retain(|p| Arc::strong_count(p) != 1 || fits(p));
        if let Some(p) = self.pairs.iter().find(|p| Arc::strong_count(p) == 1) { return Ok(Some(p.clone())); }
        if self.pairs.len() >= PAIRS + usize::from(input_dumps()) { return Ok(None); }
        let real = Image::new(size.0, size.1, picture)?;
        let generated = match Image::new(size.0, size.1, picture) {
            Ok(image) => image,
            Err(e) => { unsafe { real.destroy(); } return Err(e); }
        };
        let p = Arc::new(Pair { real, generated });
        self.pairs.push(p.clone());
        Ok(Some(p))
    }
    unsafe fn begin(&self, i: usize) -> Result<v::CommandBuffer, String> {
        let d = &ctx().device;
        let cmd = self.cmds[i];
        unsafe {
            d.begin_command_buffer(cmd, &v::CommandBufferBeginInfo::default().flags(v::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| e.to_string())?;
            // (After the last picture's commands: the SDK's own images, the history.)
            let all = v::MemoryBarrier::default().src_access_mask(v::AccessFlags::MEMORY_WRITE).dst_access_mask(v::AccessFlags::MEMORY_READ | v::AccessFlags::MEMORY_WRITE);
            d.cmd_pipeline_barrier(cmd, v::PipelineStageFlags::ALL_COMMANDS, v::PipelineStageFlags::ALL_COMMANDS, v::DependencyFlags::empty(), &[all], &[], &[]);
            d.cmd_reset_query_pool(cmd, self.stamps, 2 * i as u32, 2);
            if i == 1 { d.cmd_reset_query_pool(cmd, self.stamps, 4, 2); }
            d.cmd_write_timestamp(cmd, v::PipelineStageFlags::TOP_OF_PIPE, self.stamps, 2 * i as u32);
        }
        Ok(cmd)
    }
    unsafe fn submit(&self, i: usize) -> Result<(), String> {
        let c = ctx();
        let cmd = self.cmds[i];
        unsafe {
            c.device.cmd_write_timestamp(cmd, v::PipelineStageFlags::BOTTOM_OF_PIPE, self.stamps, 2 * i as u32 + 1);
            c.device.end_command_buffer(cmd).map_err(|e| e.to_string())?;
            c.device.reset_fences(&[self.fences[i]]).map_err(|e| e.to_string())?;
            let Some(queue) = &c.fg_cq else { return c.submit(cmd, &[], &[], self.fences[i]); };
            // (Reached already: the flip was ready, its batches complete. The wait on the main
            // queue's timeline orders their writes before this queue's reads, as the presents'.)
            let waits = [v::SemaphoreSubmitInfo::default().semaphore(c.batches).value(crate::gpu::exec::completed_seq()).stage_mask(v::PipelineStageFlags2::ALL_COMMANDS)];
            let cbs = [v::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            let info = v::SubmitInfo2::default().wait_semaphore_infos(&waits).command_buffer_infos(&cbs);
            let q = queue.lock();
            c.device.queue_submit2(*q, &[info], self.fences[i]).map_err(|e| format!("frame generation's submission: {e}"))
        }
    }
}

/// A flip shows `image` (GENERAL, its batches complete): copied, the picture before it
/// interpolated, both handed on. Waits for the GPU only when the flip before is not done yet.
pub fn frame(image: v::Image, format: v::Format, size: (u32, u32)) -> Result<(), String> {
    let at = Instant::now();
    let flip = crate::gpu::FRAMES.load(Relaxed);
    if STOP.load(Relaxed) { return Ok(()); }
    {
        let mut busy = IN_FLIGHT.lock();
        while *busy {
            if LANDED.wait_for(&mut busy, Duration::from_secs(5)).timed_out() && *busy {
                return Err("the last frame's generation is not done after 5 s".into());
            }
        }
    }
    let interval = QUEUE.lock().interval;
    let ready = if !enabled() {
        None
    } else if room(interval, tick_ns()) {
        take_inputs(image)
    } else {
        if let Some(s) = INPUTS.lock().as_mut() { s.ready.remove(&image.as_raw()); }
        None
    };
    let mut lane = LANE.lock();
    if lane.is_none() { *lane = Some(unsafe { Lane::new()? }); }
    let lane = lane.as_mut().unwrap();
    // (None free: this flip is not shown, the next one resets the history.)
    let Some(pair) = lane.pair(size, picture_format(format))? else { STATS[4].fetch_add(1, Relaxed); return Ok(()); };
    let mut job = Job { pair: pair.clone(), at, flip, fences: lane.fences, stamps: lane.stamps, made: None, shot: false, dump: None };
    let code = match unsafe { record(lane, &mut job, image, format, size, ready) } {
        Ok(code) => code,
        Err(e) => {
            // (What was submitted still reads the title's picture and writes `pair`: done first.)
            unsafe { let _ = ctx().device.device_wait_idle(); }
            COPYING.store(0, Relaxed);
            return Err(e);
        }
    };
    *IN_FLIGHT.lock() = true;
    if lane.jobs.send(job).is_err() { return Err("frame generation's finisher is gone".into()); }
    if code != 0 { return Err(format!("native dispatch stage/code {code}")); }
    if !RUNNING.swap(true, Relaxed) {
        *THREAD.lock() = Some(std::thread::Builder::new().name("fg-present".into()).spawn(worker).map_err(|e| e.to_string())?);
    }
    Ok(())
}
/// The copy submitted, then the interpolation where there are inputs for one: the SDK's code.
unsafe fn record(lane: &mut Lane, job: &mut Job, image: v::Image, format: v::Format, size: (u32, u32), ready: Option<Ready>) -> Result<i32, String> {
    unsafe {
        let pair = job.pair.clone();
        ctx().device.reset_command_pool(lane.pool, v::CommandPoolResetFlags::empty()).map_err(|e| e.to_string())?;
        let cmd = lane.begin(0)?;
        lane.copy.record(cmd, image, format, &pair.real)?;
        barrier(cmd, image, v::ImageAspectFlags::COLOR, v::ImageLayout::GENERAL, v::ImageLayout::GENERAL);
        COPYING.store(job.flip, Relaxed);
        lane.submit(0)?;
        let Some(r) = ready else { return Ok(0) };
        let mut guard = GENERATOR.lock();
        // (A new context's making is long: the copy above is on its way meanwhile.)
        let g = context_for(&mut guard, image, format, size, &r)?;
        let cmd = lane.begin(1)?;
        (api()?.stamps)(g.context, lane.stamps, 4);
        let done = g.record(cmd, &r, &pair.real, &pair.generated, job.at)?;
        let n = DISPATCHES.fetch_add(1, Relaxed) + 1;
        let dump_now = done.code == 0 && !done.reset && input_dumps() && (DUMP_REQUEST.swap(false, Relaxed) || dump_every() > 1 && n % dump_every() == 0);
        if dump_now {
            let previous = lane.last.as_ref().map(|(p, h, _)| (&p.real, h.as_deref()));
            let rows = g.dumps(cmd, &r, &pair.real, &pair.generated, previous)?;
            job.dump = Some(Dump { rows, n, params: done.params, id: r.cap.id, previous: lane.last.as_ref().map_or(0, |l| l.2), constants: r.cap.constants.clone() });
        }
        general(cmd, &pair.generated, false);
        // (SDK error paths may already record work: submitted and waited for whatever the code.)
        lane.submit(1)?;
        (g.last, g.last_id, g.epoch) = (job.at, r.cap.id, done.epoch);
        if input_dumps() { lane.last = Some((pair, Some(r.hudless.clone()), r.cap.id)); }
        if n % 600 == 0 { diagnostic_state(); }
        // (Three in a row, to compare each with those around it.)
        job.shot = shots() && (n <= 4 || n % 300 < 3 || dump_now);
        job.made = Some((r, done.reset || done.code != 0));
        Ok(done.code)
    }
}

/// Waits for each flip's copy and interpolation and queues them for the display.
fn finisher(jobs: mpsc::Receiver<Job>) {
    crate::log::set_thread_name("fg-done");
    let c = ctx();
    let (mut n, mut copy_us, mut make_us, mut done_us) = (0u64, 0.0f64, 0.0f64, 0.0f64);
    // (The interpolation's parts: depth and motion prepared, the optical flow.)
    let (mut prepare_us, mut flow_us) = (0.0f64, 0.0f64);
    while let Ok(job) = jobs.recv() {
        let wait = |i: usize| unsafe { c.device.wait_for_fences(&[job.fences[i]], true, 5_000_000_000) };
        let r = wait(0);
        COPYING.store(0, Relaxed);
        crate::hle::libs::videoout::present_read(job.flip);
        STATS[5].fetch_add(job.at.elapsed().as_nanos() as u64, Relaxed);
        let r = r.and_then(|()| if job.made.is_some() { wait(1) } else { Ok(()) });
        if let Err(e) = r {
            // The GPU could still use them: kept, never reused (the lane stays busy).
            std::mem::forget(job);
            disable();
            fail(format!("the frame's generation: {e}"));
            return;
        }
        let done = Instant::now();
        let stamp = |i: u32| {
            let mut t = [0u64; 2];
            unsafe { c.device.get_query_pool_results(job.stamps, 2 * i, &mut t, v::QueryResultFlags::TYPE_64) }.ok()
                .map_or(0.0, |()| t[1].saturating_sub(t[0]) as f64 * c.limits.timestamp_period as f64 / 1e3)
        };
        let copied = stamp(0);
        let made_us = if job.made.is_some() { stamp(1) } else { 0.0 };
        let Job { pair, at, flip, made, shot, dump, stamps, .. } = job;
        let generated = made.as_ref().is_some_and(|(_, reset)| !reset);
        let late = done.duration_since(at);
        if let Some((r, _)) = &made {
            COMPUTE_MS.store((made_us / 1e3).to_bits(), Relaxed);
            INPUT_AGE.store((r.cap.at.elapsed().as_secs_f64() * 1000.0).to_bits(), Relaxed);
            DISPATCH_NS.fetch_add((made_us * 1e3) as u64, Relaxed);
            n += 1;
            copy_us += copied;
            let mut t = [0u64; 4];
            if unsafe { c.device.get_query_pool_results(stamps, 2, &mut t, v::QueryResultFlags::TYPE_64) }.is_ok() {
                let us = |a: u64, b: u64| b.saturating_sub(a) as f64 * c.limits.timestamp_period as f64 / 1e3;
                prepare_us += us(t[0], t[2]);
                flow_us += us(t[2], t[3]);
            }
            make_us += made_us;
            done_us += late.as_secs_f64() * 1e6;
        }
        if let Some(d) = dump { save_readbacks(d.rows, d.n, &d.params, d.id, d.previous, &d.constants); }
        drop(made);
        // (The lane is free: the next flip may record.)
        *IN_FLIGHT.lock() = false;
        LANDED.notify_all();
        let line = {
            let at = ns(at);
            let mut q = QUEUE.lock();
            if let Some(prev) = q.previous {
                let interval = at.saturating_sub(prev);
                if (5_000_000..=100_000_000).contains(&interval) { q.interval = (q.interval * 7 + interval) / 8; }
                if generated && interval <= 100_000_000 {
                    q.frames.push_back(Frame { pair: pair.clone(), at: prev + interval / 2, flip, generated: true, shot });
                }
            }
            if generated {
                let late = late.as_nanos() as u64;
                q.made = if late > q.made { q.made + (late - q.made) / 2 } else { q.made - (q.made - late) / 64 };
            }
            q.plain = if generated { 0 } else { q.plain.saturating_add(1) };
            q.previous = Some(at);
            q.paused = false;
            q.frames.push_back(Frame { pair, at, flip, generated: false, shot });
            while q.frames.len() > 2 * PAIRS { q.frames.pop_front(); STATS[4].fetch_add(1, Relaxed); }
            STATS[0].fetch_add(1, Relaxed);
            (generated && n >= 600).then(|| format!("{:.2} ms between real frames, playback {:.1} ms behind them", q.interval as f64 / 1e6, lag(q.interval, q.made, tick_ns()) as f64 / 1e6))
        };
        WAKE.notify_all();
        if let Some(line) = line {
            let k = 1e3 * n as f64;
            let s = counters();
            crate::info!("FG: {n} frames made: GPU {:.2} ms for the copy and {:.2} ms for the frame between ({:.2} depth and motion, {:.2} optical flow), done {:.2} ms after the flip; {line}; shown so far {} real, {} generated, {} refreshes without a new one, {} dropped",
                copy_us / k, make_us / k, prepare_us / k, flow_us / k, done_us / k, s[1], s[2], s[3], s[4]);
            (n, copy_us, make_us, done_us, prepare_us, flow_us) = (0, 0.0, 0.0, 0.0, 0.0, 0.0);
        }
    }
}

/// When the display's next slot is: half a millisecond after its next refresh, where the presents'
/// shown times tell them (`displayclock::grid`), one slot a refresh; else a refresh after the last.
fn next_slot(last: Instant, number: &mut u64, tick: Duration) -> Instant {
    const AFTER: Duration = Duration::from_micros(500);
    let now = Instant::now();
    if let Some(g) = crate::displayclock::grid() {
        *number = if *number == 0 || *number > g.count + 4 { g.count + 1 } else { (*number + 1).max(g.count) };
        return (g.last + AFTER + g.period * (*number - g.count) as u32).max(now);
    }
    *number = 0;
    (last + tick).max(now)
}
fn worker() {
    crate::log::set_thread_name("fg-present");
    // (Every slot, for the checks: `DS_PLAY_TELEMETRY=1`, or the pacing named outright.)
    let csv = crate::platform::write_watch::play_telemetry() || std::env::var_os("DS_FG_PACING").is_some();
    let mut file = if csv { crate::run_dir().and_then(|p| std::fs::File::create(p.join("fg-adaptive.csv")).ok()) } else { None };
    if let Some(f) = file.as_mut() { let _ = writeln!(f, "slot_ns,flip,source_ns,generated,repeat,age_ms,playback_ms,present_ok,present_ms"); }
    let mut next = Instant::now(); let mut number = 0u64; let mut last: Option<Frame> = None; let mut last_time = None;
    while !STOP.load(Relaxed) {
        let tick = tick_ns();
        let mut q = QUEUE.lock();
        if q.paused { last = None; last_time = None; }
        let now = Instant::now();
        if now < next { WAKE.wait_for(&mut q, next - now); continue; }
        if q.paused || q.frames.is_empty() && last.is_none() {
            WAKE.wait_for(&mut q, Duration::from_nanos(tick)); next = Instant::now(); continue;
        }
        // Without interpolations to place between real frames, holding real frames back only
        // adds latency and uneven repeats: show each as soon as it is ready.
        let slot = ns(now); let lag = if q.plain >= PLAIN_RUN { 0 } else { lag(q.interval, q.made, tick) };
        let index = select(q.frames.iter().enumerate().map(|(i,f)| (i,f.at)), slot.saturating_sub(lag), last_time, tick);
        let repeat = index.is_none();
        if let Some(i) = index {
            let f = q.frames[i].clone(); last_time = Some(f.at);
            q.frames.retain(|x| x.at > f.at); last = Some(f);
        }
        drop(q);
        if let Some(f) = last.as_ref() {
            let image = if f.generated { &f.pair.generated } else { &f.pair.real };
            let _guard = PresentScope::new(f.generated);
            crate::gpu::vk::framewatch::SHOWN_FLIP.store(f.flip, Relaxed);
            if !repeat && f.shot { vk::present::shot_next(); }
            // FIFO retains the last image when no new source is ready.
            let ok = !repeat && vk::present::present(vk::present::Source::Image { image: image.image(), format: v::Format::from_raw(image.desc.format as i32),
                layout: v::ImageLayout::GENERAL, width: image.desc.width, height: image.desc.height, hdr: false, buffer: 0 });
            // Linux present() waits its blit fence before returning. This CPU Arc is
            // therefore sufficient to keep the source alive, including resize/minimize.
            if ok || repeat {
                STATS[if repeat { 3 } else if f.generated { 2 } else { 1 }].fetch_add(1, Relaxed);
                if f.generated && !repeat { GENERATED.fetch_add(1, Relaxed); }
                STATS[6].fetch_add(slot.saturating_sub(f.at), Relaxed);
            }
            if let Some(out) = file.as_mut() {
                let _ = writeln!(out, "{slot},{},{},{},{},{:.3},{:.3},{ok},{:.3}", f.flip, f.at, f.generated, repeat,
                    slot.saturating_sub(f.at) as f64/1e6, lag as f64/1e6, now.elapsed().as_secs_f64()*1e3);
            }
        }
        next = next_slot(next, &mut number, Duration::from_nanos(tick));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const T120: u64 = 8_333_333;
    #[test]
    fn presenter_recursion_and_generated_tag_are_thread_local() {
        assert!(!bypass_present_hook());
        let outer = PresentScope::new(true);
        assert!(presenting()); assert!(bypass_present_hook());
        std::thread::spawn(|| { assert!(!presenting()); assert!(!bypass_present_hook()); }).join().unwrap();
        { let _inner = PresentScope::new(false); assert!(!presenting()); assert!(bypass_present_hook()); }
        assert!(presenting()); drop(outer); assert!(!bypass_present_hook());
    }
    /// Plays ten seconds of a game flipping every `interval` (each flip `jitter(i)` later) on a
    /// display of `tick`, each picture done `made` after its flip: the times of the pictures
    /// shown, and the refreshes without a new one.
    fn play(interval: u64, made: u64, tick: u64, jitter: impl Fn(u64) -> u64) -> (Vec<u64>, u64) {
        const TEN: u64 = 10_000_000_000;
        let flips: Vec<u64> = (0..TEN / interval).map(|i| i * interval + jitter(i)).collect();
        let (mut shown, mut repeats, mut last) = (Vec::new(), 0, None);
        let back = lag(interval, made, tick);
        for slot in (0..TEN / tick).map(|i| i * tick + 500_000) {
            let there: Vec<(usize, u64)> = flips.iter().enumerate().take_while(|(_, f)| **f + made <= slot)
                .flat_map(|(i, &f)| [(2 * i, if i > 0 { (flips[i - 1] + f) / 2 } else { f }), (2 * i + 1, f)])
                .enumerate().map(|(k, (_, at))| (k, at)).collect();
            match select(there.iter().copied(), slot.saturating_sub(back), last, tick) {
                Some(i) => { last = Some(there[i].1); shown.push(there[i].1); }
                None => repeats += 1,
            }
        }
        (shown, repeats)
    }
    #[test]
    fn sixty_on_a_120_hz_display_fills_every_refresh() {
        // (Flips on the display's grid, each up to 2 ms late, as a frame ready late in a refresh.)
        let (shown, repeats) = play(2 * T120, 6_000_000, T120, |i| (i * 7919 % 2_000) * 1_000);
        assert!(shown.windows(2).all(|w| w[0] < w[1]));
        assert!(repeats < 12, "{repeats} refreshes without a new picture");
        assert!(shown.len() > 1185);
    }
    #[test]
    fn slower_frames_are_shown_in_order_without_falling_behind() {
        for interval in [22_000_000, 27_000_000, 40_000_000] {
            let (shown, _) = play(interval, 9_000_000, T120, |_| 0);
            assert!(shown.windows(2).all(|w| w[0] < w[1]));
            // Every picture, real and between, has its turn.
            assert!(shown.len() as u64 + 8 >= 20_000_000_000 / interval, "{} of {}", shown.len(), 20_000_000_000 / interval);
            assert!(10_000_000_000 - shown.last().unwrap() < 4 * interval);
        }
    }
    #[test]
    fn a_stall_is_caught_up_by_the_newest() {
        assert_eq!(select([(0, 10), (1, 15), (2, 20)].into_iter(), 20, None, 8), Some(0));
        assert_eq!(select([(0, 10), (1, 15), (2, 20)].into_iter(), 20, Some(10), 8), Some(1));
        assert_eq!(select([(0, 10), (1, 15), (2, 20)].into_iter(), 60, None, 8), Some(2));
        assert_eq!(select([(0, 10), (1, 15)].into_iter(), 9, None, 8), None);
        assert_eq!(select([(0, 10), (1, 15)].into_iter(), 40, Some(15), 8), None);
    }
    #[test]
    fn playback_waits_for_the_picture_between() {
        for made in [2_000_000, 7_000_000, 9_000_000, 20_000_000] {
            let due = lag(2 * T120, made, T120) - T120; // after the second flip
            assert!(due + T120 / 2 + 1 >= made, "made {made}, due {due}");
        }
        assert!(lag(2 * T120, 5_000_000, T120) < lag(2 * T120, 12_000_000, T120));
    }
}
