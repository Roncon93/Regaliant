//! Front end 2's uploads into the mirror recorded as one dispatch of a copy kernel
//! (`rdna::kernels::page_copy`) instead of vkCmdCopyBuffer regions.
//!
//! On a discrete GPU RADV records every region of a copy whose source is not device-local as CP
//! DMA (radv_meta_buffer.c, "Prefer CP DMA for GTT on dGPUs due to slow PCIe"): the command
//! processor copies the regions one after another. Front end 2's uploads come from guest memory
//! (host imports and the guest memory chunks, both system memory) in runs of ~10 pages, ~230 runs
//! and ~8 MB a frame walking at the benchmark spot (Linux AMD, RX 9060 XT), where the batches'
//! prologues took ~1-1.75 ms of GPU time a slow frame. The kernel copies a batch's pieces (4 KiB
//! at most each, listed in the batch slot's list) with every compute unit reading across PCIe.
//!
//! Walking at the benchmark spot (3 rounds, interleaved, P101f): 57.2 fps against 56.8 with the
//! copies, ahead or level in every round; GPU busy p90 15.6 ms against 16.1, the graphics
//! queue's parallel runs 2.0 ms a frame against 2.2 (2026-12-03).
//!
//! On by default on Linux (RADV, where the copies are CP DMA); `DS_UPK=0`: copies as before,
//! `DS_UPK=1`: the kernel elsewhere too (not measured on Windows, where the copies may use a copy
//! engine). Copies it cannot take stay copies: not into the mirror, offsets or size not 16-byte
//! multiples, a source without a device address, or past the slot's list (LIST_ENTRIES pieces).

use super::vk::ctx;
use ash::vk;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Pieces a batch's list holds (16 bytes each).
pub const LIST_ENTRIES: usize = 32768;
pub const LIST_BYTES: u64 = LIST_ENTRIES as u64 * 16;
/// Bytes a piece copies at most (a workgroup's).
pub const PIECE: u64 = 4096;

struct Upk {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
}

static UPK: OnceLock<Option<Upk>> = OnceLock::new();

/// [dispatches, pieces, bytes, copies left to vkCmdCopyBuffer: for want of list room, not into
/// the mirror, offsets or size not 16-byte multiples, a source without a device address].
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

fn wanted() -> bool {
    static W: OnceLock<bool> = OnceLock::new();
    *W.get_or_init(|| match std::env::var("DS_UPK").ok().as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => cfg!(target_os = "linux"),
    })
}

fn get() -> Option<&'static Upk> {
    UPK.get_or_init(|| match make() {
        Ok(u) => {
            crate::info!("upk: front end 2's mirror uploads by the copy kernel ({} pieces a batch; `DS_UPK=0`: copies)", LIST_ENTRIES);
            Some(u)
        }
        Err(e) => {
            crate::warn!("upk: the copy kernel is off: {e}");
            None
        }
    })
    .as_ref()
}

fn make() -> Result<Upk, String> {
    let c = ctx();
    if c.buffer_address(super::resident::mirror_buffer().ok_or("no mirror")?.0) == 0 {
        return Err("no buffer device addresses".into());
    }
    unsafe {
        let ranges = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::COMPUTE, offset: 0, size: 8 }];
        let layout = c.device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&ranges), None).map_err(|e| format!("page copy layout: {e}"))?;
        let code = rdna::kernels::page_copy();
        let module = c.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None).map_err(|e| format!("page copy module: {e}"))?;
        let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
        let ci = vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout);
        let pipeline = super::pcache::with_cache('i', 0x5a6b_0001, |cache| c.device.create_compute_pipelines(cache, &[ci], None)).map_err(|(_, e)| format!("page copy pipeline: {e}"));
        c.device.destroy_shader_module(module, None);
        Ok(Upk { pipeline: pipeline?[0], layout })
    }
}

/// The mirror's uploads go through the kernel (`wanted`, the pipeline made).
pub fn on() -> bool {
    wanted() && get().is_some()
}

/// Lists front end 2's uploads among `copies` (into the mirror `mbuf`, whose offset 0 is device
/// address `maddr`) as pieces at `list` (`list_addr` on the GPU; LIST_ENTRIES room) and records
/// one dispatch copying them into `cmd`; those copies are taken out of `copies`. The prologue's
/// barriers order it as the copies were (their destinations are distinct ranges).
pub fn take_and_record(cmd: vk::CommandBuffer, copies: &mut Vec<(vk::Buffer, vk::Buffer, vk::BufferCopy)>, mbuf: vk::Buffer, maddr: u64, list: *mut u8, list_addr: u64) {
    let Some(u) = get() else { return };
    let c = ctx();
    let ents = list as *mut [u32; 4];
    let mut n = 0usize;
    let mut bytes = 0u64;
    let mut left = [0u64; 4];
    let mut last: (vk::Buffer, u64) = (vk::Buffer::null(), 0);
    copies.retain(|&(s, d, r)| {
        if d != mbuf {
            left[1] += 1;
            return true;
        }
        if r.size == 0 || (r.src_offset | r.dst_offset | r.size | maddr) & 15 != 0 {
            left[2] += 1;
            return true;
        }
        let pieces = r.size.div_ceil(PIECE) as usize;
        if n + pieces > LIST_ENTRIES {
            left[0] += 1;
            return true;
        }
        let sa = if last.0 == s {
            last.1
        } else {
            let a = c.buffer_address(s);
            last = (s, a);
            a
        };
        if sa == 0 || sa & 15 != 0 {
            left[3] += 1;
            return true;
        }
        let mut off = 0;
        while off < r.size {
            let len = (r.size - off).min(PIECE);
            let (src, dst) = (sa + r.src_offset + off, maddr + r.dst_offset + off);
            let k = (len / 16 - 1) as u32;
            // (Write-combined memory: one 16-byte store an entry, in order.)
            unsafe { ents.add(n).write([src as u32 | k >> 4, (src >> 32) as u32, dst as u32 | (k & 15), (dst >> 32) as u32]) };
            n += 1;
            off += len;
        }
        bytes += r.size;
        false
    });
    for (i, &v) in left.iter().enumerate() {
        if v != 0 {
            STATS[3 + i].fetch_add(v, Ordering::Relaxed);
        }
    }
    if n == 0 {
        return;
    }
    unsafe {
        c.device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, u.pipeline);
        let mut first = 0usize;
        while first < n {
            let k = (n - first).min(65535);
            let a = list_addr + 16 * first as u64;
            let pcs = [a as u32, (a >> 32) as u32];
            c.device.cmd_push_constants(cmd, u.layout, vk::ShaderStageFlags::COMPUTE, 0, std::slice::from_raw_parts(pcs.as_ptr() as *const u8, 8));
            c.device.cmd_dispatch(cmd, k as u32, 1, 1);
            STATS[0].fetch_add(1, Ordering::Relaxed);
            first += k;
        }
    }
    STATS[1].fetch_add(n as u64, Ordering::Relaxed);
    STATS[2].fetch_add(bytes, Ordering::Relaxed);
}

/// Status line (empty when off).
pub fn line() -> String {
    if !wanted() {
        return String::new();
    }
    let s: Vec<u64> = STATS.iter().map(|v| v.load(Ordering::Relaxed)).collect();
    format!(
        "    mirror uploads by the copy kernel (`DS_UPK`): {} dispatches, {} pieces ({} MiB); prologue copies left to vkCmdCopyBuffer: {} past a batch's list, {} not into the mirror, {} not 16-byte aligned, {} from a source without a device address\n",
        s[0],
        s[1],
        s[2] >> 20,
        s[3],
        s[4],
        s[5],
        s[6]
    )
}
