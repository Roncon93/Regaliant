#pragma once
// What the Linux upscaling bridges share (upscale_bridge.cpp: FSR 3.1; upscale_fsr4_bridge.cpp:
// FSR 4; upscale_xess_bridge.cpp: XeSS; upscale_dlss_bridge.cpp: DLSS): the parameters
// platform/linux/upscale.rs gives them, and the pass that makes their own copies of the title's
// colour, depth and motion (upscale_prepare.comp).
#include <vulkan/vulkan.h>
#include <cstdint>
#include <cstring>
#include "upscale_prepare.h" // glslangValidator --vn regaliant_upscale_prepare_spv

struct Image { uint64_t image, view; uint32_t format, width, height, reserved; };
struct Params {
    Image color, depth, motion, output;
    /// In render pixels, x right and y down.
    float jitter_x, jitter_y;
    float near_plane, far_plane, fov, milliseconds;
    uint32_t reset, reserved;
    /// The camera's: this frame's clip space to the last one's, unjittered, row major.
    float reprojection[16];
};
static_assert(sizeof(Image)==32 && sizeof(Params)==224, "Rust bridge ABI");

/// An image of the bridge's own, in GENERAL layout from its first use on.
struct Own {
    VkImage image{}; VkDeviceMemory memory{}; VkImageView view{}; VkFormat format{};
};
/// The colour, depth and motion the upscaler reads.
struct Prepared {
    VkDevice device{};
    PFN_vkCmdPushDescriptorSetKHR push{};
    VkDescriptorSetLayout descriptors{};
    VkPipelineLayout layout{};
    VkPipeline pipeline{};
    Own motion, depth, colour;
    bool fresh = true;
    uint32_t render_width=0, render_height=0;
    ~Prepared() {
        if (!device) return;
        for (auto* o : {&motion,&depth,&colour}) {
            if (o->view) vkDestroyImageView(device,o->view,nullptr);
            if (o->image) vkDestroyImage(device,o->image,nullptr);
            if (o->memory) vkFreeMemory(device,o->memory,nullptr);
        }
        if (pipeline) vkDestroyPipeline(device,pipeline,nullptr);
        if (layout) vkDestroyPipelineLayout(device,layout,nullptr);
        if (descriptors) vkDestroyDescriptorSetLayout(device,descriptors,nullptr);
    }
    /// 0, or a negative number that says what failed.
    int make(VkPhysicalDevice physical,VkDevice d,uint32_t w,uint32_t h) {
        device=d;render_width=w;render_height=h;
        if (auto e=prepare_pass()) return 1000-int(e);
        if (auto e=image(physical,motion,VK_FORMAT_R16G16_SFLOAT)) return 1100-int(e);
        if (auto e=image(physical,depth,VK_FORMAT_R32_SFLOAT)) return 1200-int(e);
        if (auto e=image(physical,colour,VK_FORMAT_R16G16B16A16_SFLOAT)) return 1300-int(e);
        return 0;
    }

    VkResult image(VkPhysicalDevice physical,Own& o,VkFormat format) {
        o.format=format;
        VkImageCreateInfo ii{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
        ii.imageType=VK_IMAGE_TYPE_2D;ii.format=format;ii.extent={render_width,render_height,1};ii.mipLevels=1;ii.arrayLayers=1;
        ii.samples=VK_SAMPLE_COUNT_1_BIT;ii.usage=VK_IMAGE_USAGE_SAMPLED_BIT|VK_IMAGE_USAGE_STORAGE_BIT;
        VkResult e=vkCreateImage(device,&ii,nullptr,&o.image);if(e) return e;
        VkMemoryRequirements need{};vkGetImageMemoryRequirements(device,o.image,&need);
        VkPhysicalDeviceMemoryProperties types{};vkGetPhysicalDeviceMemoryProperties(physical,&types);
        uint32_t type=UINT32_MAX;
        for(uint32_t i=0;i<types.memoryTypeCount && type==UINT32_MAX;++i)
            if((need.memoryTypeBits>>i&1) && (types.memoryTypes[i].propertyFlags&VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)) type=i;
        if(type==UINT32_MAX) return VK_ERROR_OUT_OF_DEVICE_MEMORY;
        VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};mai.allocationSize=need.size;mai.memoryTypeIndex=type;
        e=vkAllocateMemory(device,&mai,nullptr,&o.memory);if(e) return e;
        e=vkBindImageMemory(device,o.image,o.memory,0);if(e) return e;
        VkImageViewCreateInfo vi{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
        vi.image=o.image;vi.viewType=VK_IMAGE_VIEW_TYPE_2D;vi.format=format;
        vi.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
        return vkCreateImageView(device,&vi,nullptr,&o.view);
    }
    static VkDescriptorType kind(uint32_t i) { return i<2 || i==4 ? VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE : VK_DESCRIPTOR_TYPE_STORAGE_IMAGE; }
    VkResult prepare_pass() {
        push=reinterpret_cast<PFN_vkCmdPushDescriptorSetKHR>(vkGetDeviceProcAddr(device,"vkCmdPushDescriptorSetKHR"));
        if(!push) return VK_ERROR_EXTENSION_NOT_PRESENT;
        VkDescriptorSetLayoutBinding bindings[6]{};
        for(uint32_t i=0;i<6;++i) bindings[i]={i,kind(i),1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr};
        VkDescriptorSetLayoutCreateInfo di{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
        di.flags=VK_DESCRIPTOR_SET_LAYOUT_CREATE_PUSH_DESCRIPTOR_BIT_KHR;di.bindingCount=6;di.pBindings=bindings;
        VkResult e=vkCreateDescriptorSetLayout(device,&di,nullptr,&descriptors);if(e) return e;
        const VkPushConstantRange pc{VK_SHADER_STAGE_COMPUTE_BIT,0,72};
        VkPipelineLayoutCreateInfo li{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
        li.setLayoutCount=1;li.pSetLayouts=&descriptors;li.pushConstantRangeCount=1;li.pPushConstantRanges=&pc;
        e=vkCreatePipelineLayout(device,&li,nullptr,&layout);if(e) return e;
        VkShaderModuleCreateInfo mi{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        mi.codeSize=sizeof(regaliant_upscale_prepare_spv);mi.pCode=regaliant_upscale_prepare_spv;
        VkShaderModule module{};e=vkCreateShaderModule(device,&mi,nullptr,&module);if(e) return e;
        VkComputePipelineCreateInfo pi{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
        pi.layout=layout;pi.stage={VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO};
        pi.stage.stage=VK_SHADER_STAGE_COMPUTE_BIT;pi.stage.module=module;pi.stage.pName="main";
        e=vkCreateComputePipelines(device,VK_NULL_HANDLE,1,&pi,nullptr,&pipeline);
        vkDestroyShaderModule(device,module,nullptr);
        return e;
    }
    void prepare(VkCommandBuffer cmd,const Params& p) {
        VkImageMemoryBarrier first[3]{};
        const Own* own[]={&motion,&depth,&colour};
        for(int i=0;i<3;++i) {
            auto& b=first[i];b.sType=VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            b.srcAccessMask=VK_ACCESS_SHADER_READ_BIT;b.dstAccessMask=VK_ACCESS_SHADER_WRITE_BIT;
            b.oldLayout=fresh?VK_IMAGE_LAYOUT_UNDEFINED:VK_IMAGE_LAYOUT_GENERAL;b.newLayout=VK_IMAGE_LAYOUT_GENERAL;
            b.srcQueueFamilyIndex=b.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;
            b.image=own[i]->image;b.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
        }
        fresh=false;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,0,nullptr,3,first);
        const VkImageView views[]={reinterpret_cast<VkImageView>(p.motion.view),reinterpret_cast<VkImageView>(p.depth.view),motion.view,depth.view,
            reinterpret_cast<VkImageView>(p.color.view),colour.view};
        VkDescriptorImageInfo info[6]{};VkWriteDescriptorSet writes[6]{};
        for(uint32_t i=0;i<6;++i) {
            info[i]={VK_NULL_HANDLE,views[i],VK_IMAGE_LAYOUT_GENERAL};
            writes[i]={VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET};writes[i].dstBinding=i;writes[i].descriptorCount=1;
            writes[i].descriptorType=kind(i);writes[i].pImageInfo=&info[i];
        }
        vkCmdBindPipeline(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,pipeline);
        push(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,layout,0,6,writes);
        float pc[18];std::memcpy(pc,p.reprojection,64);pc[16]=p.jitter_x;pc[17]=p.jitter_y;
        vkCmdPushConstants(cmd,layout,VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(pc),pc);
        vkCmdDispatch(cmd,(render_width+7)/8,(render_height+7)/8,1);
        VkMemoryBarrier barrier{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
        barrier.srcAccessMask=VK_ACCESS_SHADER_WRITE_BIT;barrier.dstAccessMask=VK_ACCESS_SHADER_READ_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,1,&barrier,0,nullptr,0,nullptr);
    }
};
