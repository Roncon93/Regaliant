// Optional Linux XeSS upscaling bridge. Built by scripts/linux-build-framegen.py, not by Cargo.
// Intel gives XeSS as a Windows library alone: libxess.dll, the file the Windows package of
// Regaliant has in `upscalers`, unchanged. It runs here through upscale_winlib.hpp and
// upscale_wincpp.hpp, by its public Vulkan interface (interface facts from the SDK's xess.h and
// xess_vk.h, as in crates/native/src/upscale/xess.rs).
#include <dlfcn.h>
#include <memory>
#include "upscale_common.hpp"
#include "upscale_wincpp.hpp"

namespace {
constexpr char FILE_NAME[]="libxess.dll";
constexpr char FILE_HASH[]="251659dd84a3e84de67c886a4186e01f3eca49b00641906fe38bb6b807e5d5b7";

struct Size { uint32_t x,y; };
struct View { VkImageView view;VkImage image;VkImageSubresourceRange range;VkFormat format;uint32_t width,height; };
struct Execute {
    View color,velocity,depth,exposure,mask,output;
    float jitter_x,jitter_y,exposure_scale;uint32_t reset,width,height;
    Size bases[6];
};
struct Init {
    Size output;int32_t quality;uint32_t flags,creation_mask,visible_mask;
    VkDeviceMemory buffers;uint64_t buffers_at;VkDeviceMemory textures;uint64_t textures_at;VkPipelineCache cache;
};
static_assert(sizeof(View)==48 && sizeof(Execute)==360 && offsetof(Execute,jitter_x)==288 && sizeof(Init)==64,"XeSS API");
// Reversed depth, its own exposure.
constexpr uint32_t FLAGS=1u<<1|1u<<8;

using Names=WIN int32_t(*)(VkInstance,VkPhysicalDevice,uint32_t*,const char* const**);
using Features=WIN int32_t(*)(VkInstance,VkPhysicalDevice,void**);
using Create=WIN int32_t(*)(VkInstance,VkPhysicalDevice,VkDevice,void**);
using Build=WIN int32_t(*)(void*,VkPipelineCache,bool,uint32_t);
using Initialize=WIN int32_t(*)(void*,const Init*);
using Run=WIN int32_t(*)(void*,VkCommandBuffer,const Execute*);
using Scale=WIN int32_t(*)(void*,float,float);
using Destroy=WIN int32_t(*)(void*);
using Log=WIN void(*)(const char*,int32_t);
using Logging=WIN int32_t(*)(void*,int32_t,Log);
struct Library {
    winlib::Module module;
    Names names;Features features;Create create;Build build;Initialize init;Run run;Scale scale;Destroy destroy;Logging logging;
    template<class F> bool get(F& f,const char* name) { f=reinterpret_cast<F>(module.find(name));return f!=nullptr; }
};

std::string folder() {
    Dl_info i{};
    if (!dladdr(reinterpret_cast<void*>(folder),&i) || !i.dli_fname) return ".";
    const std::string p=i.dli_fname;const size_t s=p.rfind('/');
    return s==std::string::npos?".":p.substr(0,s);
}
/// The library, opened once (null: it cannot be, the reason in the notes).
Library* library() {
    static Library l;
    static const bool ok=[]{
        winlib::more=&wincpp::offered();
        if (const std::string e=l.module.open(folder()+"/"+FILE_NAME,FILE_HASH);!e.empty()) { winlib::note(e);return false; }
        return l.get(l.names,"xessVKGetRequiredDeviceExtensions") && l.get(l.features,"xessVKGetRequiredDeviceFeatures") && l.get(l.create,"xessVKCreateContext")
            && l.get(l.build,"xessVKBuildPipelines") && l.get(l.init,"xessVKInit") && l.get(l.run,"xessVKExecute") && l.get(l.scale,"xessSetVelocityScale")
            && l.get(l.destroy,"xessDestroyContext") && l.get(l.logging,"xessSetLoggingCallback");
    }();
    return ok?&l:nullptr;
}
WIN void message(const char* text,int32_t level) { if (text) winlib::note((level>=3?"error: ":"")+std::string(text)); }

struct State {
    Prepared in;
    void* context=nullptr;
    uint32_t width=0,height=0;
    ~State() { if (context) winlib::enter([&]{ library()->destroy(context); }); }
};
View view(uint64_t image,uint64_t v,uint32_t format,uint32_t w,uint32_t h) {
    return {reinterpret_cast<VkImageView>(v),reinterpret_cast<VkImage>(image),{VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1},VkFormat(format),w,h};
}
std::string said;
} // namespace

extern "C" uint32_t regaliant_up_abi() { return 1; }
extern "C" uint32_t regaliant_up_takes(uint32_t format) { return format==VK_FORMAT_R16G16B16A16_SFLOAT || format==VK_FORMAT_B10G11R11_UFLOAT_PACK32; }
extern "C" const char* regaliant_up_notes() { said=winlib::take_notes();return said.c_str(); }
/// The game's way to give its queue work (before the first context).
extern "C" void regaliant_up_submit(VkResult(*f)(VkQueue,uint32_t,const VkSubmitInfo*,VkFence)) { winlib::submit=f; }
/// What XeSS asks of the device on this card, in words (for the stand-alone test).
extern "C" const char* regaliant_up_needs(VkInstance instance,VkPhysicalDevice physical) {
    winlib::instance=instance;
    Library* l=library();said="extensions:";
    if (!l) return regaliant_up_notes();
    uint32_t n=0;const char* const* names=nullptr;void* chain=nullptr;int32_t e=-1,g=-1;
    winlib::enter([&]{ e=l->names(instance,physical,&n,&names);g=l->features(instance,physical,&chain); });
    for (uint32_t i=0;i<n && !e;++i) said+=std::string(" ")+names[i];
    said+=" ("+std::to_string(e)+"); features:";
    for (auto* s=static_cast<const VkBaseInStructure*>(chain);s && !g;s=s->pNext) {
        said+=" "+std::to_string(s->sType)+"[";
        size_t size=0;
        switch (int(s->sType)) {
        case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: size=sizeof(VkPhysicalDeviceFeatures2);break;
        case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES: size=sizeof(VkPhysicalDeviceVulkan11Features);break;
        case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES: size=sizeof(VkPhysicalDeviceVulkan12Features);break;
        case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES: size=sizeof(VkPhysicalDeviceVulkan13Features);break;
        default: size=20;
        }
        for (size_t i=0;16+4*i+4<=size;++i) if (reinterpret_cast<const uint32_t*>(s+1)[i]==1) said+=std::to_string(i)+" ";
        said+="]";
    }
    said+=" ("+std::to_string(g)+"); "+winlib::take_notes();
    return said.c_str();
}
extern "C" int regaliant_up_create(VkInstance instance,VkPhysicalDevice physical,VkDevice device,
    uint32_t render_width,uint32_t render_height,uint32_t width,uint32_t height,uint32_t,void** result) {
    *result=nullptr;
    try {
        winlib::instance=instance;winlib::device=device;
        auto s=std::make_unique<State>();
        s->width=width;s->height=height;
        if (int e=s->in.make(physical,device,render_width,render_height)) return e;
        Library* l=library();
        if (!l) return 1;
        // (Its quality settings are render sizes: the one the game renders at decides.)
        const float ratio=float(width)/float(render_width);
        const int32_t quality=ratio>2.15f?100:ratio>1.85f?101:ratio>1.6f?102:ratio>1.4f?103:ratio>1.15f?104:106;
        int32_t e=-1;
        if (!winlib::enter([&]{
            if ((e=l->create(instance,physical,device,&s->context))) return;
            l->logging(s->context,2,message);
            if ((e=l->build(s->context,VK_NULL_HANDLE,true,FLAGS))) return;
            Init i{};i.output={width,height};i.quality=quality;i.flags=FLAGS;
            e=l->init(s->context,&i);
        })) { s->context=nullptr;return 2; }
        if (e<0 || !s->context) return 100-e;
        *result=s.release();
        return 0;
    } catch (...) { return -2; }
}
extern "C" int regaliant_up_dispatch(void* state,VkCommandBuffer cmd,const Params* p) {
    auto& s=*static_cast<State*>(state);
    auto& in=s.in;in.prepare(cmd,*p);
    Execute x{};
    x.color=view(reinterpret_cast<uint64_t>(in.colour.image),reinterpret_cast<uint64_t>(in.colour.view),in.colour.format,in.render_width,in.render_height);
    x.velocity=view(reinterpret_cast<uint64_t>(in.motion.image),reinterpret_cast<uint64_t>(in.motion.view),in.motion.format,in.render_width,in.render_height);
    x.depth=view(reinterpret_cast<uint64_t>(in.depth.image),reinterpret_cast<uint64_t>(in.depth.view),in.depth.format,in.render_width,in.render_height);
    x.output=view(p->output.image,p->output.view,p->output.format,p->output.width,p->output.height);
    x.jitter_x=p->jitter_x;x.jitter_y=p->jitter_y;x.exposure_scale=1;x.reset=p->reset;
    x.width=in.render_width;x.height=in.render_height;
    // Its inputs in the layout it wants, for its commands alone.
    const auto move=[&](VkImageLayout from,VkImageLayout to,VkAccessFlags before,VkAccessFlags after) {
        VkImageMemoryBarrier b[3]{};
        for (int i=0;i<3;++i) {
            b[i]={VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};b[i].oldLayout=from;b[i].newLayout=to;b[i].srcAccessMask=before;b[i].dstAccessMask=after;
            b[i].srcQueueFamilyIndex=b[i].dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;b[i].image=(&x.color)[i].image;b[i].subresourceRange=x.color.range;
        }
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,0,0,nullptr,0,nullptr,3,b);
    };
    Library* l=library();int32_t e=-1;
    move(VK_IMAGE_LAYOUT_GENERAL,VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,VK_ACCESS_MEMORY_WRITE_BIT,VK_ACCESS_SHADER_READ_BIT);
    // The title's vectors are fractions of the screen, this frame less the last: XeSS's are
    // pixels toward the last one.
    const bool back=winlib::enter([&]{ l->scale(s.context,-float(in.render_width),-float(in.render_height));e=l->run(s.context,cmd,&x); });
    move(VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,VK_IMAGE_LAYOUT_GENERAL,VK_ACCESS_SHADER_READ_BIT,VK_ACCESS_MEMORY_READ_BIT|VK_ACCESS_MEMORY_WRITE_BIT);
    return !back?-3:e<0?e:0;
}
extern "C" void regaliant_up_destroy(void* state) { delete static_cast<State*>(state); }
