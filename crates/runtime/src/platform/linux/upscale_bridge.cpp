// Optional Linux FSR 3.1 upscaling bridge. Built by scripts/linux-build-framegen.py, not by Cargo.
// The pinned MIT SDK owns the upscaling passes; Regaliant gives it the title's images
// (platform/linux/upscale.rs) and its own copies of the depth and motion.
#include <FidelityFX/host/ffx_fsr3upscaler.h>
#include <FidelityFX/host/backends/vk/ffx_vk.h>
#include <cstdlib>
#include <memory>
#include "upscale_common.hpp"

struct State {
    Prepared in;
    uint32_t width=0, height=0;
    FfxInterface backend{};
    FfxFsr3UpscalerContext up{};
    void* scratch = nullptr;
    uint32_t shared = 0, made = 0;
    bool shared_ok = false, up_ok = false;
    FfxResourceInternal resources[3]{};
    ~State() {
        if (up_ok) ffxFsr3UpscalerContextDestroy(&up);
        for (uint32_t i=0; i<made; ++i) backend.fpDestroyResource(&backend,resources[i],shared);
        if (shared_ok) backend.fpDestroyBackendContext(&backend,shared);
        std::free(scratch);
    }
    FfxResource get(uint32_t i) { return backend.fpGetResource(&backend,resources[i]); }
};
// Every image enters and leaves in GENERAL layout (the SDK's unordered-access state).
static FfxResource resource(uint64_t image,uint32_t format,uint32_t w,uint32_t h,FfxResourceUsage usage,const wchar_t* name) {
    FfxResourceDescription d{};
    d.type=FFX_RESOURCE_TYPE_TEXTURE2D;
    d.format=ffxGetSurfaceFormatVK(static_cast<VkFormat>(format));
    d.width=w;d.height=h;d.depth=1;d.mipCount=1;d.usage=usage;
    return ffxGetResourceVK(reinterpret_cast<void*>(image),d,name,FFX_RESOURCE_STATE_UNORDERED_ACCESS);
}
// The Linux SDK omits the Windows swapchain proxy but its backend still installs this callback
// (framegen_bridge.cpp has the same one).
extern "C" FfxErrorCode ffxSetFrameGenerationConfigToSwapchainVK(FfxFrameGenerationConfig const*) {
    return FFX_ERROR_INCOMPLETE_INTERFACE;
}
extern "C" uint32_t regaliant_up_abi() { return 1; }
/// Whether the SDK reads images of this format.
extern "C" uint32_t regaliant_up_takes(uint32_t format) {
    return ffxGetSurfaceFormatVK(static_cast<VkFormat>(format))!=FFX_SURFACE_FORMAT_UNKNOWN;
}
extern "C" int regaliant_up_create(VkInstance instance,VkPhysicalDevice physical,VkDevice device,
    uint32_t render_width,uint32_t render_height,uint32_t width,uint32_t height,uint32_t infinite,void** result) {
    *result=nullptr;
    try {
        auto s=std::make_unique<State>();
        s->width=width;s->height=height;
        if (int e=s->in.make(physical,device,render_width,render_height)) return e;
        VkDeviceContext dc{device,physical,vkGetDeviceProcAddr,vkGetInstanceProcAddr,instance};
        // The upscaler's context and the images it shares with other effects.
        const auto bytes=ffxGetScratchMemorySizeVK(physical,2);
        if (posix_memalign(&s->scratch,64,bytes)) return -1;
        std::memset(s->scratch,0,bytes);
        if (int e=ffxGetInterfaceVK(&s->backend,ffxGetDeviceVK(&dc),s->scratch,bytes,2)) return 100+(e&0xff);
        if (int e=s->backend.fpCreateBackendContext(&s->backend,FFX_EFFECT_SHAREDRESOURCES,nullptr,&s->shared)) return 200+(e&0xff);
        s->shared_ok=true;
        FfxFsr3UpscalerContextDescription d{};
        d.flags=FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE|FFX_FSR3UPSCALER_ENABLE_AUTO_EXPOSURE|FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED;
        if (infinite) d.flags|=FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE;
        d.maxRenderSize={render_width,render_height};d.maxUpscaleSize={width,height};d.backendInterface=s->backend;
        if (int e=ffxFsr3UpscalerContextCreate(&s->up,&d)) return 300+(e&0xff);
        s->up_ok=true;
        FfxFsr3UpscalerSharedResourceDescriptions r{};
        if (int e=ffxFsr3UpscalerGetSharedResourceDescriptions(&s->up,&r)) return 400+(e&0xff);
        for (auto* desc : {&r.dilatedDepth,&r.dilatedMotionVectors,&r.reconstructedPrevNearestDepth}) {
            if (int e=s->backend.fpCreateResource(&s->backend,desc,s->shared,&s->resources[s->made])) return 500+(e&0xff);
            ++s->made;
        }
        *result=s.release();
        return 0;
    } catch (...) { return -2; }
}
/// Records one frame's upscaling. The caller orders the title's work before it and what reads
/// the output after it.
extern "C" int regaliant_up_dispatch(void* state,VkCommandBuffer cmd,const Params* p) {
    auto& s=*static_cast<State*>(state);
    auto& in=s.in;in.prepare(cmd,*p);
    FfxFsr3UpscalerDispatchDescription d{};
    d.commandList=ffxGetCommandListVK(cmd);
    d.color=resource(reinterpret_cast<uint64_t>(in.colour.image),in.colour.format,in.render_width,in.render_height,FFX_RESOURCE_USAGE_READ_ONLY,L"Regaliant colour");
    d.depth=resource(reinterpret_cast<uint64_t>(in.depth.image),in.depth.format,in.render_width,in.render_height,FFX_RESOURCE_USAGE_READ_ONLY,L"Regaliant depth");
    d.motionVectors=resource(reinterpret_cast<uint64_t>(in.motion.image),in.motion.format,in.render_width,in.render_height,FFX_RESOURCE_USAGE_READ_ONLY,L"Regaliant motion");
    d.output=resource(p->output.image,p->output.format,p->output.width,p->output.height,FFX_RESOURCE_USAGE_UAV,L"Regaliant upscaled");
    d.dilatedDepth=s.get(0);d.dilatedMotionVectors=s.get(1);d.reconstructedPrevNearestDepth=s.get(2);
    d.jitterOffset={p->jitter_x,p->jitter_y};
    // The title's vectors are fractions of the screen, this frame less the last: FSR's are pixels
    // toward the last one.
    d.motionVectorScale={-float(in.render_width),-float(in.render_height)};
    d.renderSize={in.render_width,in.render_height};d.upscaleSize={s.width,s.height};
    d.frameTimeDelta=p->milliseconds;d.preExposure=1.0f;d.reset=p->reset!=0;
    d.cameraNear=p->near_plane;d.cameraFar=p->far_plane;d.cameraFovAngleVertical=p->fov;d.viewSpaceToMetersFactor=1.0f;
    return ffxFsr3UpscalerContextDispatch(&s.up,&d);
}
extern "C" void regaliant_up_destroy(void* state) { delete static_cast<State*>(state); }
