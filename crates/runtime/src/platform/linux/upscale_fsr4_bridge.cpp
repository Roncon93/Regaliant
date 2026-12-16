// Optional Linux FSR 4 upscaling bridge. Built by scripts/linux-build-framegen.py, not by Cargo.
// AMD gives FSR 4's Vulkan version as a Windows library alone (FSR SDK 2.4.0, MIT):
// amd_fidelityfx_upscaler_vk.dll, the file the Windows package of Regaliant has in `upscalers`.
// It runs here through upscale_winlib.hpp, and needs a card whose driver has cooperative
// matrices of 8-bit floats (RDNA 4); interface facts from the SDK's headers ffx_api.h,
// ffx_upscale.h and vk/ffx_api_vk.h, as in crates/native/src/upscale/fsr.rs.
#include <dlfcn.h>
#include <memory>
#include "upscale_common.hpp"
#include "upscale_winlib.hpp"

namespace {
constexpr char FILE_NAME[]="amd_fidelityfx_upscaler_vk.dll";
constexpr char FILE_HASH[]="4a7e895af6e0b615d40a84d59eb8c2b1054ad91cdd0c739567940270d51bdab7";

struct Header { uint64_t type;Header* next; };
struct Dims { uint32_t width,height; };
struct Resource { void* resource;uint32_t type,format,width,height,depth,mips,flags,usage,state,pad; };
struct CreateUpscale { Header header;uint32_t flags;Dims max_render,max_upscale;WIN void(*message)(uint32_t,const char16_t*); };
struct CreateBackend { Header header;VkDevice device;VkPhysicalDevice physical;void* proc; };
struct DispatchUpscale {
    Header header;VkCommandBuffer cmd;
    Resource color,depth,motion,exposure,reactive,transparency,output;
    float jitter[2],motion_scale[2];
    Dims render,upscale;
    bool sharpen;float sharpness,milliseconds,pre_exposure;
    bool reset;float near_plane,far_plane,fov,meters;uint32_t flags;
};
struct QueryProvider { Header header;uint64_t id;const char* name; };
static_assert(sizeof(Resource)==48 && sizeof(CreateUpscale)==48 && sizeof(CreateBackend)==40 && sizeof(DispatchUpscale)==432 && offsetof(DispatchUpscale,near_plane)==412,"FSR API");

using Create=WIN uint32_t(*)(void**,Header*,const void*);
using Destroy=WIN uint32_t(*)(void**,const void*);
using Query=WIN uint32_t(*)(void**,Header*);
using Dispatch=WIN uint32_t(*)(void**,const Header*);
struct Library { winlib::Module module;Create create;Destroy destroy;Query query;Dispatch dispatch;bool ok=false; };

/// The folder this bridge is in: AMD's library beside it.
std::string folder() {
    Dl_info i{};
    if (!dladdr(reinterpret_cast<void*>(folder),&i) || !i.dli_fname) return ".";
    const std::string p=i.dli_fname;const size_t s=p.rfind('/');
    return s==std::string::npos?".":p.substr(0,s);
}
/// The library, opened once for the process's device.
Library& library() {
    static Library l;
    static const bool opened=[]{
        if (const std::string e=l.module.open(folder()+"/"+FILE_NAME,FILE_HASH);!e.empty()) { winlib::note(e);return false; }
        l.create=reinterpret_cast<Create>(l.module.find("ffxCreateContext"));l.destroy=reinterpret_cast<Destroy>(l.module.find("ffxDestroyContext"));
        l.query=reinterpret_cast<Query>(l.module.find("ffxQuery"));l.dispatch=reinterpret_cast<Dispatch>(l.module.find("ffxDispatch"));
        return l.create && l.destroy && l.query && l.dispatch;
    }();
    l.ok=opened;
    return l;
}
WIN void message(uint32_t type,const char16_t* text) { if (text) winlib::note((type?"warning: ":"error: ")+winlib::narrow(text)); }

struct State {
    Prepared in;
    void* context=nullptr;
    uint32_t width=0,height=0;
    ~State() { if (context) winlib::enter([&]{ library().destroy(&context,nullptr); }); }
};
/// The FSR API's number of a format (its header's mapping; 0: none).
uint32_t surface(uint32_t format) {
    switch (format) {
    case VK_FORMAT_R16G16B16A16_SFLOAT: return 4;
    case VK_FORMAT_R8G8B8A8_UNORM: return 10;
    case VK_FORMAT_B8G8R8A8_UNORM: return 14;
    case VK_FORMAT_B10G11R11_UFLOAT_PACK32: return 16;
    case VK_FORMAT_A2B10G10R10_UNORM_PACK32: return 17;
    case VK_FORMAT_R16G16_SFLOAT: return 18;
    case VK_FORMAT_R32_SFLOAT: return 28;
    default: return 0;
    }
}
// Every image enters and leaves in GENERAL layout (the API's unordered-access state).
Resource resource(uint64_t image,uint32_t format,uint32_t w,uint32_t h,bool written=false) {
    return {reinterpret_cast<void*>(image),2,surface(format),w,h,1,1,0,written?2u:0u,2,0};
}
std::string said;
} // namespace

extern "C" uint32_t regaliant_up_abi() { return 1; }
extern "C" uint32_t regaliant_up_takes(uint32_t format) { return surface(format)!=0; }
/// What the library and its host said since the last call, for the game's log.
extern "C" const char* regaliant_up_notes() { said=winlib::take_notes();return said.c_str(); }
extern "C" int regaliant_up_create(VkInstance instance,VkPhysicalDevice physical,VkDevice device,
    uint32_t render_width,uint32_t render_height,uint32_t width,uint32_t height,uint32_t,void** result) {
    *result=nullptr;
    try {
        winlib::instance=instance;winlib::device=device;
        winlib::extensions={"VK_KHR_cooperative_matrix","VK_EXT_shader_float8","VK_KHR_synchronization2","VK_KHR_shader_float16_int8",
            "VK_KHR_dedicated_allocation","VK_EXT_subgroup_size_control","VK_EXT_descriptor_indexing"};
        auto s=std::make_unique<State>();
        s->width=width;s->height=height;
        if (int e=s->in.make(physical,device,render_width,render_height)) return e;
        Library& l=library();
        if (!l.ok) return 1;
        // (High dynamic range, reversed depth, its own exposure. Its far plane is the camera's.)
        CreateBackend backend{{0x01000003,nullptr},device,physical,reinterpret_cast<void*>(winlib::proc)};
        CreateUpscale create{{0x00010000,&backend.header},1u<<0|1u<<3|1u<<5,{render_width,render_height},{width,height},message};
        uint32_t e=~0u;
        if (!winlib::enter([&]{ e=l.create(&s->context,&create.header,nullptr); })) { s->context=nullptr;return 2; }
        if (e || !s->context) { s->context=nullptr;return 100+int(e&0xff); }
        QueryProvider version{{6,nullptr},0,nullptr};
        if (winlib::enter([&]{ e=l.query(&s->context,&version.header); }) && !e && version.name) winlib::note(std::string("provider ")+version.name);
        *result=s.release();
        return 0;
    } catch (...) { return -2; }
}
/// Records one frame's upscaling. The caller orders the title's work before it and what reads
/// the output after it.
extern "C" int regaliant_up_dispatch(void* state,VkCommandBuffer cmd,const Params* p) {
    auto& s=*static_cast<State*>(state);
    auto& in=s.in;in.prepare(cmd,*p);
    DispatchUpscale d{};
    d.header={0x00010001,nullptr};d.cmd=cmd;
    d.color=resource(reinterpret_cast<uint64_t>(in.colour.image),in.colour.format,in.render_width,in.render_height);
    d.depth=resource(reinterpret_cast<uint64_t>(in.depth.image),in.depth.format,in.render_width,in.render_height);
    d.motion=resource(reinterpret_cast<uint64_t>(in.motion.image),in.motion.format,in.render_width,in.render_height);
    d.output=resource(p->output.image,p->output.format,p->output.width,p->output.height,true);
    d.jitter[0]=p->jitter_x;d.jitter[1]=p->jitter_y;
    // The title's vectors are fractions of the screen, this frame less the last: FSR's are pixels
    // toward the last one.
    d.motion_scale[0]=-float(in.render_width);d.motion_scale[1]=-float(in.render_height);
    d.render={in.render_width,in.render_height};d.upscale={s.width,s.height};
    d.milliseconds=p->milliseconds;d.pre_exposure=1;d.reset=p->reset!=0;
    d.near_plane=p->near_plane;d.far_plane=p->far_plane;d.fov=p->fov;d.meters=1;
    uint32_t e=~0u;
    if (!winlib::enter([&]{ e=library().dispatch(&s.context,&d.header); })) return -3;
    return int(e);
}
extern "C" void regaliant_up_destroy(void* state) { delete static_cast<State*>(state); }
