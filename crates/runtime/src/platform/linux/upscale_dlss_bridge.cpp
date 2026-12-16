// Optional Linux DLSS upscaling bridge. Built by scripts/linux-build-framegen.py alone, and only
// with --dlss: whoever builds it takes NVIDIA's files from NVIDIA and accepts NVIDIA's licence
// (docs/linux-upscaling.md). Nothing of NVIDIA's is in this repository. It calls the DLSS SDK's
// public interface (nvsdk_ngx_vk.h), as its programming guide describes.
//
// UNTESTED ON NVIDIA CARDS: written on a PC with an AMD one.
#include <dlfcn.h>
#include <cstdio>
#include <memory>
#include <mutex>
#include <string>
#include <vector>
#include "upscale_common.hpp"
#include <nvsdk_ngx_helpers_vk.h>

namespace {
/// The port's own (the same as on Windows, gpu/upscale.rs).
constexpr char PROJECT[]="48421953-2aae-4cec-9b59-7e92288edb4a";
constexpr char ENGINE[]="1.0";
/// "Not at this size": the title's TAA keeps this view, DLSS stays for the others (upscale.rs).
constexpr int WRONG_SIZE=7000;

/// One call of NGX's at a time.
std::recursive_mutex calls;
std::mutex heard;
std::string notes,said;
void note(const std::string& s) {
    std::lock_guard g(heard);
    if (notes.size()<2000) notes+=(notes.empty()?"":"; ")+s;
}
void NVSDK_CONV message(const char* text,NVSDK_NGX_Logging_Level,NVSDK_NGX_Feature) { if (text) note(text); }
std::string hex(unsigned v) { char b[16];std::snprintf(b,sizeof b,"0x%08x",v);return b; }

/// NGX takes paths as wide strings (UTF-32 here).
std::wstring wide(const std::string& s) {
    std::wstring w;
    for (size_t i=0;i<s.size();) {
        const unsigned char c=s[i++];
        const int more=c>=0xf0?3:c>=0xe0?2:c>=0xc0?1:0;
        wchar_t v=more==3?c&7:more==2?c&15:more==1?c&31:c;
        for (int k=0;k<more && i<s.size();++k) v=v<<6|(static_cast<unsigned char>(s[i++])&63);
        w+=v;
    }
    return w;
}
std::string folder() {
    Dl_info i{};
    if (!dladdr(reinterpret_cast<void*>(folder),&i) || !i.dli_fname) return ".";
    const std::string p=i.dli_fname;const size_t s=p.rfind('/');
    return s==std::string::npos?".":p.substr(0,s);
}
std::wstring data=L"/tmp";
/// Where NGX looks for DLSS (this library's folder), and its messages for the game's log alone.
const NVSDK_NGX_FeatureCommonInfo& common() {
    static const std::wstring here=wide(folder());
    static const wchar_t* const paths[]={here.c_str()};
    static const NVSDK_NGX_FeatureCommonInfo c=[]{
        NVSDK_NGX_FeatureCommonInfo i{};
        i.PathListInfo.Path=paths;i.PathListInfo.Length=1;
        i.LoggingInfo.LoggingCallback=message;i.LoggingInfo.MinimumLoggingLevel=NVSDK_NGX_LOGGING_LEVEL_ON;i.LoggingInfo.DisableOtherLoggingSinks=true;
        return i;
    }();
    return c;
}
NVSDK_NGX_FeatureDiscoveryInfo discovery() {
    NVSDK_NGX_FeatureDiscoveryInfo d{};
    d.SDKVersion=NVSDK_NGX_Version_API;d.FeatureID=NVSDK_NGX_Feature_SuperSampling;
    d.Identifier.IdentifierType=NVSDK_NGX_Application_Identifier_Type_Project_Id;
    d.Identifier.v.ProjectDesc={PROJECT,NVSDK_NGX_ENGINE_TYPE_CUSTOM,ENGINE};
    d.ApplicationDataPath=data.c_str();d.FeatureInfo=&common();
    return d;
}
/// Extension names NGX gave, kept for the process's life. Where the driver has no answer to the
/// newer question (`r`), the older one's, which names the instance's and the device's together.
int32_t keep(NVSDK_NGX_Result r,uint32_t n,const VkExtensionProperties* e,bool device,std::vector<std::string>& names,std::vector<const char*>& list,const char* const** out) {
    names.clear();list.clear();
    if (NVSDK_NGX_SUCCEED(r)) {
        for (uint32_t i=0;i<n && e;++i) names.emplace_back(e[i].extensionName);
    } else {
        unsigned counts[2]{};const char** lists[2]{};
        const auto old=NVSDK_NGX_VULKAN_RequiredExtensions(&counts[0],&lists[0],&counts[1],&lists[1]);
        if (NVSDK_NGX_FAILED(old)) { note("DLSS's extensions "+hex(r)+", "+hex(old));return -1; }
        for (unsigned i=0;i<counts[device];++i) names.emplace_back(lists[device][i]);
    }
    for (const auto& s : names) list.push_back(s.c_str());
    *out=list.data();
    return int32_t(list.size());
}

/// NGX's start, once for the process's device, and what it says of DLSS here.
int start(VkInstance instance,VkPhysicalDevice physical,VkDevice device) {
    static const int result=[&]{
        NVSDK_NGX_Result r=NVSDK_NGX_VULKAN_Init_with_ProjectID(PROJECT,NVSDK_NGX_ENGINE_TYPE_CUSTOM,ENGINE,data.c_str(),instance,physical,device,
            vkGetInstanceProcAddr,vkGetDeviceProcAddr,&common(),NVSDK_NGX_Version_API);
        if (NVSDK_NGX_FAILED(r)) { note("NGX's start "+hex(r));return 1; }
        NVSDK_NGX_Parameter* p=nullptr;
        r=NVSDK_NGX_VULKAN_GetCapabilityParameters(&p);
        if (NVSDK_NGX_FAILED(r) || !p) { note("NGX's capabilities "+hex(r));return 2; }
        int old=0,there=0,allowed=0;
        NVSDK_NGX_Parameter_GetI(p,NVSDK_NGX_Parameter_SuperSampling_NeedsUpdatedDriver,&old);
        NVSDK_NGX_Parameter_GetI(p,NVSDK_NGX_Parameter_SuperSampling_Available,&there);
        NVSDK_NGX_Parameter_GetI(p,NVSDK_NGX_Parameter_SuperSampling_FeatureInitResult,&allowed);
        NVSDK_NGX_VULKAN_DestroyParameters(p);
        if (there) return 0;
        note(old?"DLSS needs a newer NVIDIA driver":"DLSS is not available on this card or driver (it needs an RTX card; "+hex(allowed)+")");
        return old?3:4;
    }();
    return result;
}

/// DLSS's mode for a render size (as on Windows, gpu/upscale.rs dlss_mode).
NVSDK_NGX_PerfQuality_Value mode(float ratio) {
    return ratio<1.2f?NVSDK_NGX_PerfQuality_Value_DLAA:ratio<1.6f?NVSDK_NGX_PerfQuality_Value_MaxQuality:ratio<1.9f?NVSDK_NGX_PerfQuality_Value_Balanced
        :ratio<2.6f?NVSDK_NGX_PerfQuality_Value_MaxPerf:NVSDK_NGX_PerfQuality_Value_UltraPerformance;
}
struct State {
    Prepared in;
    VkDevice device{};
    uint32_t width=0,height=0;
    NVSDK_NGX_PerfQuality_Value quality{};
    NVSDK_NGX_Parameter* parameters=nullptr;
    NVSDK_NGX_Handle* feature=nullptr;
    ~State() {
        std::lock_guard g(calls);
        if (feature) NVSDK_NGX_VULKAN_ReleaseFeature(feature);
        if (parameters) NVSDK_NGX_VULKAN_DestroyParameters(parameters);
    }
    /// Whether DLSS takes this render size for this output: outside its range each frame fails.
    bool fits() {
        void* f=nullptr;
        NVSDK_NGX_Parameter_GetVoidPointer(parameters,NVSDK_NGX_Parameter_DLSSOptimalSettingsCallback,&f);
        if (!f) return true;
        NVSDK_NGX_Parameter_SetUI(parameters,NVSDK_NGX_Parameter_Width,width);
        NVSDK_NGX_Parameter_SetUI(parameters,NVSDK_NGX_Parameter_Height,height);
        NVSDK_NGX_Parameter_SetI(parameters,NVSDK_NGX_Parameter_PerfQualityValue,quality);
        NVSDK_NGX_Parameter_SetI(parameters,NVSDK_NGX_Parameter_RTXValue,0);
        if (NVSDK_NGX_FAILED(reinterpret_cast<PFN_NVSDK_NGX_DLSS_GetOptimalSettingsCallback>(f)(parameters))) return true;
        unsigned low[2]{},high[2]{};
        NVSDK_NGX_Parameter_GetUI(parameters,NVSDK_NGX_Parameter_DLSS_Get_Dynamic_Min_Render_Width,&low[0]);
        NVSDK_NGX_Parameter_GetUI(parameters,NVSDK_NGX_Parameter_DLSS_Get_Dynamic_Min_Render_Height,&low[1]);
        NVSDK_NGX_Parameter_GetUI(parameters,NVSDK_NGX_Parameter_DLSS_Get_Dynamic_Max_Render_Width,&high[0]);
        NVSDK_NGX_Parameter_GetUI(parameters,NVSDK_NGX_Parameter_DLSS_Get_Dynamic_Max_Render_Height,&high[1]);
        if (!high[0] || !high[1]) return true;
        const bool ok=in.render_width>=low[0] && in.render_width<=high[0] && in.render_height>=low[1] && in.render_height<=high[1];
        if (!ok) note("it takes "+std::to_string(low[0])+"x"+std::to_string(low[1])+" to "+std::to_string(high[0])+"x"+std::to_string(high[1]));
        return ok;
    }
    /// DLSS itself, made in the first frame's commands (it uploads its networks there).
    NVSDK_NGX_Result make(VkCommandBuffer cmd) {
        NVSDK_NGX_DLSS_Create_Params c{};
        c.Feature.InWidth=in.render_width;c.Feature.InHeight=in.render_height;
        c.Feature.InTargetWidth=width;c.Feature.InTargetHeight=height;c.Feature.InPerfQualityValue=quality;
        c.InFeatureCreateFlags=NVSDK_NGX_DLSS_Feature_Flags_IsHDR|NVSDK_NGX_DLSS_Feature_Flags_MVLowRes|NVSDK_NGX_DLSS_Feature_Flags_DepthInverted|NVSDK_NGX_DLSS_Feature_Flags_AutoExposure;
        const auto r=NGX_VULKAN_CREATE_DLSS_EXT1(device,cmd,1,1,&feature,parameters,&c);
        VkMemoryBarrier b{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
        b.srcAccessMask=VK_ACCESS_MEMORY_WRITE_BIT;b.dstAccessMask=VK_ACCESS_MEMORY_READ_BIT|VK_ACCESS_MEMORY_WRITE_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,0,1,&b,0,nullptr,0,nullptr);
        return r;
    }
};
NVSDK_NGX_Resource_VK resource(VkImageView view,VkImage image,VkFormat format,uint32_t w,uint32_t h,bool written) {
    return NVSDK_NGX_Create_ImageView_Resource_VK(view,image,{VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1},format,w,h,written);
}
} // namespace

extern "C" uint32_t regaliant_up_abi() { return 1; }
extern "C" uint32_t regaliant_up_takes(uint32_t format) { return format==VK_FORMAT_R16G16B16A16_SFLOAT || format==VK_FORMAT_B10G11R11_UFLOAT_PACK32; }
extern "C" const char* regaliant_up_notes() { std::lock_guard g(heard);said.swap(notes);notes.clear();return said.c_str(); }
/// A folder NGX may write in (before anything else).
extern "C" void regaliant_up_data_dir(const char* path) { data=wide(path); }
/// The instance extensions DLSS asks for (before there is an instance): their number, or -1.
extern "C" int32_t regaliant_up_instance_extensions(const char* const** out) {
    std::lock_guard g(calls);
    static std::vector<std::string> names;static std::vector<const char*> list;
    const auto d=discovery();uint32_t n=0;VkExtensionProperties* e=nullptr;
    const auto r=NVSDK_NGX_VULKAN_GetFeatureInstanceExtensionRequirements(&d,&n,&e);
    return keep(r,n,e,false,names,list,out);
}
/// Those of the device, when DLSS runs on this card: their number, or -1 (the notes say why).
extern "C" int32_t regaliant_up_device_extensions(VkInstance instance,VkPhysicalDevice physical,const char* const** out) {
    std::lock_guard g(calls);
    static std::vector<std::string> names;static std::vector<const char*> list;
    const auto d=discovery();
    NVSDK_NGX_FeatureRequirement need{};
    auto r=NVSDK_NGX_VULKAN_GetFeatureRequirements(instance,physical,&d,&need);
    if (NVSDK_NGX_SUCCEED(r) && need.FeatureSupported!=NVSDK_NGX_FeatureSupportResult_Supported) {
        note("DLSS does not run on this card or driver (support "+std::to_string(int(need.FeatureSupported))+")");
        return -1;
    }
    // (No answer is not a no: the driver may not have the question. `start` asks again.)
    uint32_t n=0;VkExtensionProperties* e=nullptr;
    r=NVSDK_NGX_VULKAN_GetFeatureDeviceExtensionRequirements(instance,physical,&d,&n,&e);
    return keep(r,n,e,true,names,list,out);
}
extern "C" int regaliant_up_create(VkInstance instance,VkPhysicalDevice physical,VkDevice device,
    uint32_t render_width,uint32_t render_height,uint32_t width,uint32_t height,uint32_t,void** result) {
    *result=nullptr;
    try {
        std::lock_guard g(calls);
        if (int e=start(instance,physical,device)) return e;
        auto s=std::make_unique<State>();
        s->device=device;s->width=width;s->height=height;
        s->quality=mode(float(width)/float(render_width));
        if (int e=s->in.make(physical,device,render_width,render_height)) return e;
        if (const auto r=NVSDK_NGX_VULKAN_GetCapabilityParameters(&s->parameters);NVSDK_NGX_FAILED(r)) { note("NGX's parameters "+hex(r));return 5; }
        if (!s->fits()) return WRONG_SIZE;
        *result=s.release();
        return 0;
    } catch (...) { return -2; }
}
extern "C" int regaliant_up_dispatch(void* state,VkCommandBuffer cmd,const Params* p) {
    std::lock_guard g(calls);
    auto& s=*static_cast<State*>(state);
    if (!s.feature)
        if (const auto r=s.make(cmd);NVSDK_NGX_FAILED(r) || !s.feature) { note("DLSS could not be made "+hex(r));return 6; }
    auto& in=s.in;in.prepare(cmd,*p);
    // Its inputs in the layout it wants (the guide's 3.4), for its commands alone.
    const auto move=[&](VkImageLayout from,VkImageLayout to,VkAccessFlags before,VkAccessFlags after) {
        VkImageMemoryBarrier b[3]{};const VkImage images[]={in.colour.image,in.depth.image,in.motion.image};
        for (int i=0;i<3;++i) {
            b[i]={VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};b[i].oldLayout=from;b[i].newLayout=to;b[i].srcAccessMask=before;b[i].dstAccessMask=after;
            b[i].srcQueueFamilyIndex=b[i].dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;b[i].image=images[i];b[i].subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
        }
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,0,0,nullptr,0,nullptr,3,b);
    };
    const uint32_t w=in.render_width,h=in.render_height;
    auto colour=resource(in.colour.view,in.colour.image,in.colour.format,w,h,false);
    auto depth=resource(in.depth.view,in.depth.image,in.depth.format,w,h,false);
    auto motion=resource(in.motion.view,in.motion.image,in.motion.format,w,h,false);
    auto output=resource(reinterpret_cast<VkImageView>(p->output.view),reinterpret_cast<VkImage>(p->output.image),VkFormat(p->output.format),p->output.width,p->output.height,true);
    NVSDK_NGX_VK_DLSS_Eval_Params e{};
    e.Feature.pInColor=&colour;e.Feature.pInOutput=&output;e.pInDepth=&depth;e.pInMotionVectors=&motion;
    e.InJitterOffsetX=p->jitter_x;e.InJitterOffsetY=p->jitter_y;
    e.InRenderSubrectDimensions={w,h};e.InReset=p->reset?1:0;
    // The title's vectors are fractions of the screen, this frame less the last: DLSS's are
    // pixels toward the last one.
    e.InMVScaleX=-float(w);e.InMVScaleY=-float(h);
    e.InPreExposure=1;e.InExposureScale=1;e.InFrameTimeDeltaInMsec=p->milliseconds;
    move(VK_IMAGE_LAYOUT_GENERAL,VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,VK_ACCESS_MEMORY_WRITE_BIT,VK_ACCESS_SHADER_READ_BIT);
    const auto r=NGX_VULKAN_EVALUATE_DLSS_EXT(cmd,s.feature,s.parameters,&e);
    move(VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,VK_IMAGE_LAYOUT_GENERAL,VK_ACCESS_SHADER_READ_BIT,VK_ACCESS_MEMORY_READ_BIT|VK_ACCESS_MEMORY_WRITE_BIT);
    if (NVSDK_NGX_FAILED(r)) { note("DLSS's frame "+hex(r));return 7; }
    return 0;
}
extern "C" void regaliant_up_destroy(void* state) { delete static_cast<State*>(state); }
