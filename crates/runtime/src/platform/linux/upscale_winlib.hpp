#pragma once
// Hosts a Windows x64 library that only computes inside this Linux process: the upscalers whose
// makers ship their Vulkan code as a Windows library alone. The file is mapped and linked as
// Windows would, its imports answered by the few functions below, and its Vulkan calls passed to
// the driver. No window, registry, file or network function is offered: an import without an
// answer here stops the library (`stop`), never the game. Each library is one known file
// (`Module::open` checks its SHA-256), tested as that file.
//
// Calls into it go through `enter`: the Windows thread block its code reads at GS is this
// thread's own for the call (the game's is put back after), and `stop` returns from there.
#include <vulkan/vulkan.h>
#include <asm/prctl.h>
#include <pthread.h>
#include <sched.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <cmath>
#include <csetjmp>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <fstream>
#include <iterator>
#include <mutex>
#include <string>
#include <string_view>
#include <unordered_map>
#include <utility>
#include <vector>

#define WIN __attribute__((ms_abi))
namespace winlib {

// ---------------------------------------------------------------------------
// What the library said, for the game's log.

inline std::mutex note_lock;
inline std::string notes;
inline void note(const std::string& s) {
    std::lock_guard g(note_lock);
    if (notes.size()<8192) { if (!notes.empty()) notes+="; "; notes+=s; }
}
inline std::string take_notes() {
    std::lock_guard g(note_lock);
    return std::exchange(notes,{});
}

// ---------------------------------------------------------------------------
// The thread block (TEB) and the way back.

constexpr int SLOTS=8;
struct Module;
inline Module* modules[SLOTS]{};

struct Thread {
    alignas(64) uint64_t block[0x2000/8]{};
    void* tls[SLOTS]{};
    uint64_t process[0x800/8]{};
    Thread() {
        pthread_attr_t a;void* low=nullptr;size_t size=0;
        if (!pthread_getattr_np(pthread_self(),&a)) { pthread_attr_getstack(&a,&low,&size);pthread_attr_destroy(&a); }
        block[0x08/8]=reinterpret_cast<uint64_t>(low)+size;
        block[0x10/8]=reinterpret_cast<uint64_t>(low);
        block[0x30/8]=reinterpret_cast<uint64_t>(block);
        block[0x40/8]=uint64_t(getpid());block[0x48/8]=uint64_t(syscall(SYS_gettid));
        block[0x58/8]=reinterpret_cast<uint64_t>(tls);
        block[0x60/8]=reinterpret_cast<uint64_t>(process);
    }
    ~Thread() { for (void* p : tls) std::free(p); }
};
inline Thread& thread() { static thread_local Thread t;return t; }
inline thread_local jmp_buf* way_back=nullptr;

/// Ends the call into the library under way (`enter` returns false).
[[noreturn]] inline void stop(const std::string& why) {
    note(why);
    if (way_back) longjmp(*way_back,1);
    std::fprintf(stderr,"upscaler library: %s, outside a call\n",why.c_str());
    std::abort();
}
void attach_thread(Thread&);
template<class F> bool enter(F&& f) {
    Thread& t=thread();
    uint64_t before=0;
    syscall(SYS_arch_prctl,ARCH_GET_GS,&before);
    jmp_buf here;jmp_buf* const outer=way_back;
    volatile bool done=false;
    if (!setjmp(here)) {
        way_back=&here;
        syscall(SYS_arch_prctl,ARCH_SET_GS,t.block);
        attach_thread(t);
        f();
        done=true;
    }
    syscall(SYS_arch_prctl,ARCH_SET_GS,before);
    way_back=outer;
    return done;
}

// ---------------------------------------------------------------------------
// SHA-256 (the file's identity).

inline std::string sha256(const std::vector<uint8_t>& data) {
    static const auto k=[]{
        std::array<uint32_t,64> r{};int n=0;
        for (uint32_t p=2;n<64;++p) {
            bool prime=true;for (uint32_t q=2;q*q<=p;++q) prime&=p%q!=0;
            if (prime) { const long double c=cbrtl((long double)p);r[n++]=uint32_t(uint64_t((c-floorl(c))*4294967296.0L)); }
        }
        return r;
    }();
    uint32_t h[8]={0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19};
    const auto rot=[](uint32_t v,int n){ return v>>n|v<<(32-n); };
    const auto chunk=[&](const uint8_t* p){
        uint32_t w[64];
        for (int i=0;i<16;++i) w[i]=uint32_t(p[4*i])<<24|uint32_t(p[4*i+1])<<16|uint32_t(p[4*i+2])<<8|p[4*i+3];
        for (int i=16;i<64;++i) {
            const uint32_t a=w[i-15],b=w[i-2];
            w[i]=w[i-16]+(rot(a,7)^rot(a,18)^(a>>3))+w[i-7]+(rot(b,17)^rot(b,19)^(b>>10));
        }
        uint32_t v[8];std::memcpy(v,h,32);
        for (int i=0;i<64;++i) {
            const uint32_t x=v[7]+(rot(v[4],6)^rot(v[4],11)^rot(v[4],25))+((v[4]&v[5])^(~v[4]&v[6]))+k[i]+w[i];
            const uint32_t y=(rot(v[0],2)^rot(v[0],13)^rot(v[0],22))+((v[0]&v[1])^(v[0]&v[2])^(v[1]&v[2]));
            for (int j=7;j>0;--j) v[j]=v[j-1];
            v[4]+=x;v[0]=x+y;
        }
        for (int i=0;i<8;++i) h[i]+=v[i];
    };
    size_t i=0;
    for (;i+64<=data.size();i+=64) chunk(data.data()+i);
    uint8_t tail[128]{};const size_t left=data.size()-i;
    std::memcpy(tail,data.data()+i,left);tail[left]=0x80;
    const size_t n=left<56?64:128;const uint64_t bits=uint64_t(data.size())*8;
    for (int b=0;b<8;++b) tail[n-1-b]=uint8_t(bits>>(8*b));
    chunk(tail);if (n==128) chunk(tail+64);
    char out[65];for (int j=0;j<8;++j) std::snprintf(out+8*j,9,"%08x",h[j]);
    return out;
}

// ---------------------------------------------------------------------------
// Text: UTF-16 to UTF-8, and Windows' printf (its arguments: 8 bytes each).

inline std::string narrow(const char16_t* s,size_t n=SIZE_MAX) {
    std::string o;if (!s) return "(null)";
    for (size_t i=0;i<n && s[i];++i) {
        const uint32_t c=s[i];
        if (c<0x80) o+=char(c);
        else if (c<0x800) { o+=char(0xc0|c>>6);o+=char(0x80|(c&0x3f)); }
        else { o+=char(0xe0|c>>12);o+=char(0x80|(c>>6&0x3f));o+=char(0x80|(c&0x3f)); }
    }
    return o;
}
inline std::string format(const std::string& f,const uint64_t* a,bool wide) {
    std::string o;
    for (size_t i=0;i<f.size();) {
        if (f[i]!='%') { o+=f[i++];continue; }
        if (++i<f.size() && f[i]=='%') { o+='%';++i;continue; }
        std::string spec="%";
        while (i<f.size() && std::strchr("-+ #0",f[i])) spec+=f[i++];
        const auto number=[&]{
            if (i<f.size() && f[i]=='*') { spec+=std::to_string(int32_t(*a++));++i; }
            else while (i<f.size() && std::isdigit(static_cast<unsigned char>(f[i]))) spec+=f[i++];
        };
        number();
        if (i<f.size() && f[i]=='.') { spec+=f[i++];number(); }
        int size=4;bool h=false,l=false;
        while (i<f.size() && std::strchr("hlIzjtwL",f[i])) {
            if (f.compare(i,3,"I64")==0) { size=8;i+=3; }
            else if (f.compare(i,3,"I32")==0) i+=3;
            else if (f.compare(i,2,"ll")==0) { size=8;i+=2; }
            else { if (f[i]=='h') h=true;else if (f[i]=='l' || f[i]=='w') l=true;else if (f[i]!='L') size=8;++i; }
        }
        if (i>=f.size()) break;
        const char c=f[i++];char buf[512];
        switch (c) {
        case 'd':case 'i':
            std::snprintf(buf,sizeof buf,(spec+"lld").c_str(),size==8?(long long)*a:(long long)int32_t(*a));++a;o+=buf;break;
        case 'u':case 'x':case 'X':case 'o':
            std::snprintf(buf,sizeof buf,(spec+"ll"+c).c_str(),size==8?(unsigned long long)*a:(unsigned long long)uint32_t(*a));++a;o+=buf;break;
        case 'p':
            std::snprintf(buf,sizeof buf,"%016llX",(unsigned long long)*a++);o+=buf;break;
        case 'e':case 'E':case 'f':case 'F':case 'g':case 'G':case 'a':case 'A': {
            double v;std::memcpy(&v,a++,8);std::snprintf(buf,sizeof buf,(spec+c).c_str(),v);o+=buf;break; }
        case 'c':case 'C':
            o+=char(*a++);break;
        case 's':case 'S': {
            const bool w=l || (!h && (c=='s')==wide);const void* p=reinterpret_cast<const void*>(*a++);
            const size_t dot=spec.find('.');const size_t most=dot==std::string::npos?SIZE_MAX:size_t(std::atoi(spec.c_str()+dot+1));
            std::string v=!p?"(null)":w?narrow(static_cast<const char16_t*>(p),most):std::string(static_cast<const char*>(p),strnlen(static_cast<const char*>(p),most));
            const std::string field=spec.substr(0,dot)+"s";
            if (field.size()>2) { std::vector<char> b(v.size()+256);std::snprintf(b.data(),b.size(),field.c_str(),v.c_str());v=b.data(); }
            o+=v;break; }
        default: stop("a printf form not known here: "+f);
        }
    }
    return o;
}

// ---------------------------------------------------------------------------
// Windows' functions, as the libraries use them.

struct Srw { std::atomic<uint64_t> v; };
inline WIN void srw_lock(Srw* l) {
    for (int n=0;;++n) {
        uint64_t e=0;
        if (l->v.compare_exchange_weak(e,1,std::memory_order_acquire)) return;
        if (n<200) __builtin_ia32_pause();else if (n<400) sched_yield();else usleep(50);
    }
}
inline WIN uint8_t srw_try(Srw* l) { uint64_t e=0;return l->v.compare_exchange_strong(e,1,std::memory_order_acquire); }
inline WIN void srw_unlock(Srw* l) { l->v.store(0,std::memory_order_release); }
/// A sleep on a condition variable that may wake for nothing, as Windows' may: its callers look again.
inline WIN int32_t sleep_condition(void*,Srw* l,uint32_t,uint32_t) { srw_unlock(l);usleep(100);srw_lock(l);return 1; }

/// The C++ runtime's mutex (`_Mtx_internal_imp_t`): its type, the lock, the owner and its count.
struct Mtx { int32_t type,pad;void* unused;Srw lock;int32_t owner,count; };
static_assert(sizeof(Mtx)==32);
inline int32_t tid() { static thread_local const int32_t t=int32_t(syscall(SYS_gettid));return t; }
inline WIN void mtx_init(Mtx* m,int32_t type) { std::memset(static_cast<void*>(m),0,sizeof *m);m->type=type;m->owner=-1; }
inline WIN int32_t mtx_lock(Mtx* m) {
    if (__atomic_load_n(&m->owner,__ATOMIC_RELAXED)==tid()) { if (!(m->type&0x100)) return 3;++m->count;return 0; }
    srw_lock(&m->lock);__atomic_store_n(&m->owner,tid(),__ATOMIC_RELAXED);m->count=1;return 0;
}
inline WIN int32_t mtx_unlock(Mtx* m) { if (--m->count==0) { __atomic_store_n(&m->owner,-1,__ATOMIC_RELAXED);srw_unlock(&m->lock); } return 0; }

inline WIN int32_t zero() { return 0; }
inline WIN int32_t one() { return 1; }
inline WIN void nothing() {}

inline WIN void* w_malloc(size_t n) { void* p=nullptr;return posix_memalign(&p,16,n?n:1)?nullptr:p; }
inline WIN void* w_calloc(size_t a,size_t b) { void* p=w_malloc(a*b);if (p) std::memset(p,0,a*b);return p; }
inline WIN void w_free(void* p) { std::free(p); }
inline WIN void* w_memcpy(void* a,const void* b,size_t n) { return std::memcpy(a,b,n); }
inline WIN void* w_memmove(void* a,const void* b,size_t n) { return std::memmove(a,b,n); }
inline WIN void* w_memset(void* a,int32_t c,size_t n) { return std::memset(a,c,n); }
inline WIN int32_t w_memcmp(const void* a,const void* b,size_t n) { return std::memcmp(a,b,n); }
inline WIN int32_t w_strcmp(const char* a,const char* b) { return std::strcmp(a,b); }
inline WIN size_t w_strlen(const char* a) { return std::strlen(a); }
inline WIN int32_t w_strncpy_s(char* d,size_t n,const char* s,size_t c) {
    if (!d || !n) return 22;
    const size_t l=strnlen(s,c);
    if (l>=n) { if (c!=SIZE_MAX) { *d=0;return 34; } std::memcpy(d,s,n-1);d[n-1]=0;return 80; }
    std::memcpy(d,s,l);d[l]=0;return 0;
}
inline WIN int32_t w_wcscpy_s(char16_t* d,size_t n,const char16_t* s) {
    size_t l=0;while (s[l]) ++l;
    if (l>=n) { if (n) *d=0;return 34; }
    std::memcpy(d,s,2*l+2);return 0;
}

/// `_initterm`: the library's own constructors.
using Init=WIN void(*)();
using InitE=WIN int32_t(*)();
inline WIN void initterm(Init* a,Init* b) { for (;a<b;++a) if (*a) (*a)(); }
inline WIN int32_t initterm_e(InitE* a,InitE* b) { for (;a<b;++a) if (*a) if (int32_t e=(*a)()) return e;return 0; }

inline WIN int32_t vsprintf_(uint64_t,char* d,size_t n,const char* f,void*,const uint64_t* a) {
    const std::string s=format(f,a,false);
    if (d && n) { const size_t l=s.size()<n?s.size():n-1;std::memcpy(d,s.data(),l);d[l]=0; }
    return int32_t(s.size());
}
inline WIN int32_t vswprintf_s(uint64_t,char16_t* d,size_t n,const char16_t* f,void*,const uint64_t* a) {
    const std::string s=format(narrow(f),a,true);
    if (!d || s.size()>=n) { if (d && n) *d=0;return -1; }
    for (size_t i=0;i<s.size();++i) d[i]=static_cast<unsigned char>(s[i]);
    d[s.size()]=0;return int32_t(s.size());
}
inline WIN int32_t getenv_none(size_t* got,char* d,size_t n,const char*) { if (got) *got=0;if (d && n) *d=0;return 0; }

template<float(*F)(float)> WIN float f1(float v) { return F(v); }
template<double(*F)(double)> WIN double d1(double v) { return F(v); }
inline WIN float w_powf(float a,float b) { return powf(a,b); }
template<class T> int16_t number_kind(T v) {
    switch (std::fpclassify(v)) { case FP_NAN: return 2;case FP_INFINITE: return 1;case FP_ZERO: return 0;case FP_SUBNORMAL: return -2;default: return -1; }
}
inline WIN int16_t dclass(double v) { return number_kind(v); }
inline WIN int16_t fdclass(float v) { return number_kind(v); }
inline WIN int32_t dsign(double v) { return std::signbit(v)?0x8000:0; }
inline WIN int32_t fdsign(float v) { return std::signbit(v)?0x8000:0; }

inline uint64_t now(clockid_t c) { timespec t;clock_gettime(c,&t);return uint64_t(t.tv_sec)*1000000000+uint64_t(t.tv_nsec); }
inline WIN uint64_t ticks() { return now(CLOCK_MONOTONIC)/1000000; }
inline WIN int32_t counter(int64_t* v) { *v=int64_t(now(CLOCK_MONOTONIC)/100);return 1; }
inline WIN int32_t frequency(int64_t* v) { *v=10000000;return 1; }
inline WIN void file_time(uint64_t* v) { *v=now(CLOCK_REALTIME)/100+116444736000000000ull; }
inline WIN uint32_t thread_id() { return uint32_t(tid()); }
inline WIN uint32_t process_id() { return uint32_t(getpid()); }
inline WIN void* this_process() { return reinterpret_cast<void*>(-1); }
inline WIN void list_head(void* p) { std::memset(p,0,16); }
inline WIN void terminate_process() { stop("it ended its process"); }
inline WIN void debug_break() { stop("a check of its own failed (DebugBreak)"); }
inline WIN void debug_a(const char* s) { if (s) note(s); }
inline WIN void debug_w(const char16_t* s) { if (s) note(narrow(s)); }
inline WIN void* no_library(const char* n) { if (n) note(std::string("asked for ")+n+" (not given)");return nullptr; }
inline WIN void* no_library_w(const char16_t* n) { if (n) note("asked for "+narrow(n)+" (not given)");return nullptr; }
inline WIN uint32_t file_name(void*,char* d,uint32_t n) {
    static const char p[]="C:\\regaliant\\upscaler.dll";
    if (n<sizeof p) return 0;
    std::memcpy(d,p,sizeof p);return sizeof p-1;
}
inline WIN int32_t to_wide(uint32_t,uint32_t,const char* s,int32_t n,char16_t* d,int32_t m) {
    const int32_t l=n<0?int32_t(std::strlen(s))+1:n;
    if (!m) return l;
    if (m<l) return 0;
    for (int32_t i=0;i<l;++i) d[i]=static_cast<unsigned char>(s[i]);
    return l;
}
inline WIN int32_t to_narrow(uint32_t,uint32_t,const char16_t* s,int32_t n,char* d,int32_t m,const char*,int32_t*) {
    int32_t l=n;
    if (n<0) { l=0;while (s[l]) ++l;++l; }
    if (!m) return l;
    if (m<l) return 0;
    for (int32_t i=0;i<l;++i) d[i]=s[i]<0x80?char(s[i]):'?';
    return l;
}

/// The C++ runtime's exceptions: a throw ends the call into the library.
struct Text { const char* what;uint8_t owned; };
inline WIN void exception_copy(const Text* a,Text* b) { if (a->what && a->owned) { b->what=strdup(a->what);b->owned=1; } else *b={a->what,0}; }
inline WIN void exception_destroy(Text* a) { if (a->owned) std::free(const_cast<char*>(a->what));*a={nullptr,0}; }
inline WIN void throw_text(const char* s) { stop(std::string("exception: ")+(s?s:"")); }
inline WIN void throw_number(int32_t n) { stop("exception: C++ runtime error "+std::to_string(n)); }
inline WIN void bad_alloc() { stop("exception: out of memory"); }
inline WIN void terminated() { stop("it ended itself"); }
WIN void thrown(void* object,const uint32_t* info);
inline WIN void missing(const char* name) { stop(std::string("needs ")+name+", which is not offered here"); }
inline WIN int32_t mbrtowc_(char16_t* d,const char* s,size_t n,void*,const void*) { if (!n) return -2;if (d) *d=static_cast<unsigned char>(*s);return *s!=0; }
/// Storage for the C++ runtime's locale ids the library refers to.
inline uint64_t locale_ids[4]{};

// ---------------------------------------------------------------------------
// Vulkan: each function's Windows entry, passed on to the driver's.

struct Entry { const char* name;void* windows;void** real; };
template<int I,class F> struct Pass;
template<int I,class R,class... A> struct Pass<I,R(*)(A...)> {
    static inline void* real=nullptr;
    WIN static R call(A... a) { return reinterpret_cast<R(*)(A...)>(real)(a...); }
};
template<class F,int I> Entry entry(const char* n) { using P=Pass<I,F>;return {n,reinterpret_cast<void*>(&P::call),&P::real}; }
#define VK_ONE(n) entry<PFN_##n,__COUNTER__>(#n),
inline std::vector<Entry>& entries() {
    static std::vector<Entry> e={
        VK_ONE(vkAllocateCommandBuffers) VK_ONE(vkAllocateDescriptorSets) VK_ONE(vkAllocateMemory) VK_ONE(vkBeginCommandBuffer)
        VK_ONE(vkBindBufferMemory) VK_ONE(vkBindBufferMemory2) VK_ONE(vkBindImageMemory) VK_ONE(vkBindImageMemory2)
        VK_ONE(vkCmdBeginDebugUtilsLabelEXT) VK_ONE(vkCmdBeginQuery) VK_ONE(vkCmdBindDescriptorSets) VK_ONE(vkCmdBindPipeline)
        VK_ONE(vkCmdClearColorImage) VK_ONE(vkCmdCopyBuffer) VK_ONE(vkCmdCopyBufferToImage) VK_ONE(vkCmdCopyImage) VK_ONE(vkCmdCopyImageToBuffer)
        VK_ONE(vkCmdCopyQueryPoolResults) VK_ONE(vkCmdDispatch) VK_ONE(vkCmdDispatchIndirect) VK_ONE(vkCmdEndDebugUtilsLabelEXT) VK_ONE(vkCmdEndQuery)
        VK_ONE(vkCmdFillBuffer) VK_ONE(vkCmdPipelineBarrier) VK_ONE(vkCmdPipelineBarrier2) VK_ONE(vkCmdPushConstants) VK_ONE(vkCmdPushDescriptorSetKHR)
        VK_ONE(vkCmdResetQueryPool) VK_ONE(vkCmdUpdateBuffer) VK_ONE(vkCmdWriteTimestamp) VK_ONE(vkCmdWriteTimestamp2)
        VK_ONE(vkCreateBuffer) VK_ONE(vkCreateBufferView) VK_ONE(vkCreateCommandPool) VK_ONE(vkCreateComputePipelines) VK_ONE(vkCreateDescriptorPool)
        VK_ONE(vkCreateDescriptorSetLayout) VK_ONE(vkCreateDescriptorUpdateTemplate) VK_ONE(vkCreateEvent) VK_ONE(vkCreateFence) VK_ONE(vkCreateImage)
        VK_ONE(vkCreateImageView) VK_ONE(vkCreatePipelineCache) VK_ONE(vkCreatePipelineLayout) VK_ONE(vkCreateQueryPool) VK_ONE(vkCreateSampler)
        VK_ONE(vkCreateSemaphore) VK_ONE(vkCreateShaderModule)
        VK_ONE(vkDestroyBuffer) VK_ONE(vkDestroyBufferView) VK_ONE(vkDestroyCommandPool) VK_ONE(vkDestroyDescriptorPool) VK_ONE(vkDestroyDescriptorSetLayout)
        VK_ONE(vkDestroyDescriptorUpdateTemplate) VK_ONE(vkDestroyEvent) VK_ONE(vkDestroyFence) VK_ONE(vkDestroyImage) VK_ONE(vkDestroyImageView)
        VK_ONE(vkDestroyPipeline) VK_ONE(vkDestroyPipelineCache) VK_ONE(vkDestroyPipelineLayout) VK_ONE(vkDestroyQueryPool) VK_ONE(vkDestroySampler)
        VK_ONE(vkDestroySemaphore) VK_ONE(vkDestroyShaderModule)
        VK_ONE(vkDeviceWaitIdle) VK_ONE(vkEndCommandBuffer) VK_ONE(vkFlushMappedMemoryRanges) VK_ONE(vkFreeCommandBuffers) VK_ONE(vkFreeDescriptorSets)
        VK_ONE(vkFreeMemory) VK_ONE(vkGetBufferDeviceAddress) VK_ONE(vkGetBufferMemoryRequirements) VK_ONE(vkGetBufferMemoryRequirements2)
        VK_ONE(vkGetDeviceBufferMemoryRequirements) VK_ONE(vkGetDeviceImageMemoryRequirements) VK_ONE(vkGetDeviceQueue) VK_ONE(vkGetFenceStatus)
        VK_ONE(vkGetImageMemoryRequirements) VK_ONE(vkGetImageMemoryRequirements2) VK_ONE(vkGetImageSubresourceLayout) VK_ONE(vkGetPipelineCacheData)
        VK_ONE(vkGetQueryPoolResults) VK_ONE(vkGetSemaphoreCounterValue) VK_ONE(vkInvalidateMappedMemoryRanges)
        VK_ONE(vkMapMemory) VK_ONE(vkMergePipelineCaches) VK_ONE(vkResetCommandPool) VK_ONE(vkResetDescriptorPool) VK_ONE(vkResetFences)
        VK_ONE(vkResetQueryPool) VK_ONE(vkSetDebugUtilsObjectNameEXT) VK_ONE(vkSignalSemaphore) VK_ONE(vkTrimCommandPool) VK_ONE(vkUnmapMemory)
        VK_ONE(vkUpdateDescriptorSets) VK_ONE(vkUpdateDescriptorSetWithTemplate) VK_ONE(vkWaitForFences) VK_ONE(vkWaitSemaphores)
        VK_ONE(vkResetCommandBuffer) VK_ONE(vkCmdDispatchBase) VK_ONE(vkGetDeviceQueue2) VK_ONE(vkGetDescriptorSetLayoutSupport)
        VK_ONE(vkGetEventStatus) VK_ONE(vkSetEvent) VK_ONE(vkResetEvent) VK_ONE(vkCmdSetEvent) VK_ONE(vkCmdResetEvent) VK_ONE(vkCmdWaitEvents)
        VK_ONE(vkCmdPushDescriptorSetWithTemplateKHR) VK_ONE(vkCmdCopyBuffer2) VK_ONE(vkCmdCopyImage2) VK_ONE(vkCmdCopyBufferToImage2) VK_ONE(vkCmdCopyImageToBuffer2)
        // (The instance's.)
        VK_ONE(vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR) VK_ONE(vkGetPhysicalDeviceFeatures) VK_ONE(vkGetPhysicalDeviceFeatures2)
        VK_ONE(vkGetPhysicalDeviceFormatProperties) VK_ONE(vkGetPhysicalDeviceFormatProperties2) VK_ONE(vkGetPhysicalDeviceImageFormatProperties)
        VK_ONE(vkGetPhysicalDeviceMemoryProperties) VK_ONE(vkGetPhysicalDeviceMemoryProperties2) VK_ONE(vkGetPhysicalDeviceProperties)
        VK_ONE(vkGetPhysicalDeviceProperties2) VK_ONE(vkGetPhysicalDeviceQueueFamilyProperties) VK_ONE(vkGetPhysicalDeviceQueueFamilyProperties2)
        VK_ONE(vkGetPhysicalDeviceImageFormatProperties2) VK_ONE(vkGetPhysicalDeviceToolProperties) VK_ONE(vkEnumeratePhysicalDevices)
        VK_ONE(vkEnumerateInstanceVersion) VK_ONE(vkEnumerateInstanceExtensionProperties) VK_ONE(vkEnumerateInstanceLayerProperties)
    };
    return e;
}
#undef VK_ONE
inline VkInstance instance{};
inline VkDevice device{};
/// The device extensions a library may use, of those the card has: the game's device has them on
/// (platform/linux/upscale.rs), or they are Vulkan 1.3's own by now. (None named: all it has.)
inline std::vector<std::string_view> extensions;

inline WIN VkResult device_extensions(VkPhysicalDevice p,const char* layer,uint32_t* count,VkExtensionProperties* out) {
    uint32_t n=0;
    if (VkResult e=vkEnumerateDeviceExtensionProperties(p,layer,&n,nullptr)) return e;
    std::vector<VkExtensionProperties> all(n),on;
    if (VkResult e=vkEnumerateDeviceExtensionProperties(p,layer,&n,all.data());e<0) return e;
    for (auto& x : all) if (extensions.empty() || std::find(extensions.begin(),extensions.end(),x.extensionName)!=extensions.end()) on.push_back(x);
    if (!out) { *count=uint32_t(on.size());return VK_SUCCESS; }
    const uint32_t k=std::min(*count,uint32_t(on.size()));
    std::copy_n(on.begin(),k,out);*count=k;
    return k<on.size()?VK_INCOMPLETE:VK_SUCCESS;
}
/// The game's way to give its queue work (under its lock: a queue takes one caller at a time).
inline VkResult(*submit)(VkQueue,uint32_t,const VkSubmitInfo*,VkFence)=vkQueueSubmit;
inline WIN VkResult queue_submit(VkQueue q,uint32_t n,const VkSubmitInfo* s,VkFence f) { return submit(q,n,s,f); }
/// The queue empty: a fence behind all it has, waited for without the lock.
inline WIN VkResult queue_wait(VkQueue q) {
    const VkFenceCreateInfo info{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};VkFence fence{};
    VkResult e=vkCreateFence(device,&info,nullptr,&fence);if (e) return e;
    e=submit(q,0,nullptr,fence);
    if (!e) e=vkWaitForFences(device,1,&fence,VK_TRUE,UINT64_MAX);
    vkDestroyFence(device,fence,nullptr);
    return e;
}
/// A function that says what was missing once it is called.
inline void* missing_stub(const char* name) {
    static uint8_t* page=nullptr;static size_t used=0;
    if (!page || used+32>65536) {
        void* m=mmap(nullptr,65536,PROT_READ|PROT_WRITE|PROT_EXEC,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
        if (m==MAP_FAILED) return nullptr;
        page=static_cast<uint8_t*>(m);used=0;
    }
    uint8_t* p=page+used;used+=32;
    const char* kept=strdup(name);void* to=reinterpret_cast<void*>(missing);
    // mov rcx, its name; mov rax, missing; jmp rax
    p[0]=0x48;p[1]=0xb9;std::memcpy(p+2,&kept,8);p[10]=0x48;p[11]=0xb8;std::memcpy(p+12,&to,8);p[20]=0xff;p[21]=0xe0;
    return p;
}
void* vulkan(std::string_view name);
inline WIN void* proc(void*,const char* name) { return vulkan(name); }
/// The library's entry for a Vulkan function (none: the driver has not got it).
inline void* vulkan(std::string_view name) {
    if (name=="vkGetDeviceProcAddr" || name=="vkGetInstanceProcAddr") return reinterpret_cast<void*>(proc);
    if (name=="vkEnumerateDeviceExtensionProperties") return reinterpret_cast<void*>(device_extensions);
    if (name=="vkQueueSubmit") return reinterpret_cast<void*>(queue_submit);
    if (name=="vkQueueWaitIdle") return reinterpret_cast<void*>(queue_wait);
    static std::mutex lock;std::lock_guard g(lock);
    const auto real=[](const std::string& n) {
        if (n.starts_with("vkEnumerateInstance")) return reinterpret_cast<void*>(vkGetInstanceProcAddr(nullptr,n.c_str()));
        if (n.starts_with("vkGetPhysicalDevice") || n.starts_with("vkEnumerate")) return reinterpret_cast<void*>(vkGetInstanceProcAddr(instance,n.c_str()));
        return device?reinterpret_cast<void*>(vkGetDeviceProcAddr(device,n.c_str())):nullptr;
    };
    // (A name of an extension that became Vulkan's own answers by its own name too.)
    const std::string_view core=name.ends_with("KHR") || name.ends_with("EXT")?name.substr(0,name.size()-3):name;
    for (const auto n : {name,core}) for (auto& e : entries()) if (n==e.name) {
        if (!*e.real) *e.real=real(std::string(n));
        if (*e.real) return e.windows;
    }
    // One the driver has and no library here has used: said, and the call ended, when it is called.
    static std::unordered_map<std::string,void*> stubs;
    if (!real(std::string(name))) return nullptr;
    void*& stub=stubs[std::string(name)];
    if (!stub) stub=missing_stub(strdup(std::string(name).c_str()));
    return stub;
}

// ---------------------------------------------------------------------------
// The library.

struct Import { const char* name;void* to; };
/// A library's answers of its own, looked at first (upscale_wincpp.hpp).
inline const std::vector<Import>* more=nullptr;
inline const std::vector<Import>& offered() {
#define TO(n,f) {n,reinterpret_cast<void*>(f)}
    static const std::vector<Import> t={
        TO("AcquireSRWLockExclusive",srw_lock),TO("ReleaseSRWLockExclusive",srw_unlock),TO("TryAcquireSRWLockExclusive",srw_try),
        TO("SleepConditionVariableSRW",sleep_condition),TO("WakeAllConditionVariable",nothing),TO("WakeConditionVariable",nothing),
        TO("_Mtx_init_in_situ",mtx_init),TO("_Mtx_lock",mtx_lock),TO("_Mtx_unlock",mtx_unlock),TO("_Mtx_destroy_in_situ",nothing),
        TO("malloc",w_malloc),TO("calloc",w_calloc),TO("free",w_free),TO("_callnewh",zero),
        TO("memcpy",w_memcpy),TO("memmove",w_memmove),TO("memset",w_memset),TO("memcmp",w_memcmp),
        TO("strcmp",w_strcmp),TO("strlen",w_strlen),TO("strncpy_s",w_strncpy_s),TO("wcscpy_s",w_wcscpy_s),
        TO("_initterm",initterm),TO("_initterm_e",initterm_e),TO("_configure_narrow_argv",zero),TO("_initialize_narrow_environment",zero),
        // (The game keeps these libraries until it ends: nothing is run at their unloading.)
        TO("_initialize_onexit_table",zero),TO("_register_onexit_function",zero),TO("_execute_onexit_table",zero),TO("_crt_atexit",zero),TO("_cexit",nothing),
        TO("__stdio_common_vsprintf",vsprintf_),TO("__stdio_common_vswprintf_s",vswprintf_s),TO("getenv_s",getenv_none),
        TO("floorf",f1<floorf>),TO("roundf",f1<roundf>),TO("cosf",f1<cosf>),TO("sinf",f1<sinf>),TO("tanf",f1<tanf>),TO("atanf",f1<atanf>),
        TO("log2f",f1<log2f>),TO("exp2f",f1<exp2f>),TO("floor",d1<floor>),TO("log2",d1<log2>),TO("powf",w_powf),
        TO("_dclass",dclass),TO("_ldclass",dclass),TO("_fdclass",fdclass),TO("_dsign",dsign),TO("_ldsign",dsign),TO("_fdsign",fdsign),
        TO("GetTickCount64",ticks),TO("QueryPerformanceCounter",counter),TO("QueryPerformanceFrequency",frequency),TO("GetSystemTimeAsFileTime",file_time),
        TO("GetCurrentThreadId",thread_id),TO("GetCurrentProcessId",process_id),TO("GetCurrentProcess",this_process),
        TO("InitializeSListHead",list_head),TO("IsProcessorFeaturePresent",zero),TO("IsDebuggerPresent",zero),TO("DisableThreadLibraryCalls",one),
        TO("TerminateProcess",terminate_process),TO("DebugBreak",debug_break),TO("OutputDebugStringA",debug_a),TO("OutputDebugStringW",debug_w),
        TO("SetUnhandledExceptionFilter",zero),TO("UnhandledExceptionFilter",zero),
        TO("GetModuleHandleA",no_library),TO("LoadLibraryA",no_library),TO("LoadLibraryExA",no_library),TO("LoadLibraryW",no_library_w),TO("LoadLibraryExW",no_library_w),
        TO("GetProcAddress",zero),TO("FreeLibrary",one),TO("GetModuleFileNameA",file_name),
        TO("MultiByteToWideChar",to_wide),TO("WideCharToMultiByte",to_narrow),
        // (No Windows driver whose version could be told.)
        TO("GetFileVersionInfoSizeA",zero),TO("GetFileVersionInfoA",zero),TO("VerQueryValueA",zero),
        TO("__std_exception_copy",exception_copy),TO("__std_exception_destroy",exception_destroy),TO("_CxxThrowException",thrown),
        TO("__std_terminate",terminated),TO("_purecall",terminated),TO("_invoke_watson",terminated),TO("__std_type_info_destroy_list",nothing),
        TO("?_Xlength_error@std@@YAXPEBD@Z",throw_text),TO("?_Xbad_alloc@std@@YAXXZ",bad_alloc),TO("?_Throw_Cpp_error@std@@YAXH@Z",throw_number),
        TO("_Mbrtowc",mbrtowc_),
        TO("?_Id_cnt@id@locale@std@@0HA",&locale_ids[0]),TO("?id@?$numpunct@D@std@@2V0locale@2@A",&locale_ids[1]),TO("?id@?$numpunct@_W@std@@2V0locale@2@A",&locale_ids[2]),
    };
#undef TO
    return t;
}

struct Module {
    uint8_t* base=nullptr;size_t size=0;
    int slot=0;
    const uint64_t* tls=nullptr; // its thread-storage directory
    std::vector<std::pair<std::string,uint32_t>> exports;

    template<class T> T at(uint32_t rva) const { T v;std::memcpy(&v,base+rva,sizeof v);return v; }
    const char* text(uint32_t rva) const { return reinterpret_cast<const char*>(base+rva); }

    /// The library of the file, linked and started (else why not).
    std::string open(const std::string& path,const char* hash) {
        std::ifstream in(path,std::ios::binary);
        std::vector<uint8_t> d((std::istreambuf_iterator<char>(in)),{});
        if (d.size()<4096) return path+" is not there";
        // (The functions above answer what this very file asks for. Another version is refused,
        // also because its maker's signature is not checked here.)
        const char* any=std::getenv("DS_UPSCALER_UNSIGNED");
        if (sha256(d)!=hash && !(any && *any=='1')) return path+" is not the release this build knows";
        const auto u32=[&](size_t o){ uint32_t v=0;if (o+4<=d.size()) std::memcpy(&v,d.data()+o,4);return v; };
        const auto u16=[&](size_t o){ return uint16_t(u32(o)); };
        const size_t pe=u32(0x3c),opt=pe+24;
        if (u32(pe)!=0x4550 || u16(pe+4)!=0x8664 || u16(opt)!=0x20b) return "not a 64-bit Windows library";
        size=u32(opt+56);
        const uint32_t headers=u32(opt+60),sections=u16(pe+6),table=uint32_t(opt)+u16(pe+20),start=u32(opt+16);
        uint64_t wanted;std::memcpy(&wanted,d.data()+opt+24,8);
        void* m=mmap(nullptr,size,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
        if (m==MAP_FAILED) return "no memory for it";
        base=static_cast<uint8_t*>(m);
        std::memcpy(base,d.data(),std::min<size_t>(headers,d.size()));
        for (uint32_t i=0;i<sections;++i) {
            const size_t s=table+40*i;const uint32_t va=u32(s+12),from=u32(s+20),n=std::min(u32(s+8),u32(s+16));
            if (size_t(va)+n>size || size_t(from)+n>d.size()) return "its sections are damaged";
            std::memcpy(base+va,d.data()+from,n);
        }
        const auto dir=[&](int i){ return std::pair{u32(opt+112+8*i),u32(opt+116+8*i)}; };
        // Its addresses, for where it is now.
        const uint64_t delta=reinterpret_cast<uint64_t>(base)-wanted;
        for (auto [r,n]=dir(5);n>=8;) {
            const uint32_t page=at<uint32_t>(r),bytes=at<uint32_t>(r+4);
            if (bytes<8 || bytes>n) break;
            for (uint32_t o=8;o+2<=bytes;o+=2) if (const uint16_t e=at<uint16_t>(r+o);e>>12==10) {
                const uint64_t v=at<uint64_t>(page+(e&0xfff))+delta;std::memcpy(base+page+(e&0xfff),&v,8);
            }
            r+=bytes;n-=bytes;
        }
        std::string lacks;
        if (auto [r,n]=dir(1);n) for (;at<uint32_t>(r+12);r+=20) {
            const bool gpu=std::string_view(text(at<uint32_t>(r+12)))=="vulkan-1.dll";
            uint32_t to=at<uint32_t>(r+16),names=at<uint32_t>(r)?at<uint32_t>(r):to;
            for (;at<uint64_t>(names);names+=8,to+=8) {
                const uint64_t e=at<uint64_t>(names);
                const char* name=e>>63?"a function without a name":text(uint32_t(e)+2);
                void* f=gpu?vulkan(name):answer(name);
                if (!f) lacks+=std::string(lacks.empty()?"":", ")+name;
                std::memcpy(base+to,&f,8);
            }
        }
        if (!lacks.empty()) return "the driver has no "+lacks;
        if (auto [r,n]=dir(0);n) {
            const uint32_t count=at<uint32_t>(r+24),functions=at<uint32_t>(r+28),names=at<uint32_t>(r+32),numbers=at<uint32_t>(r+36);
            for (uint32_t i=0;i<count;++i) exports.emplace_back(text(at<uint32_t>(names+4*i)),at<uint32_t>(functions+4*at<uint16_t>(numbers+2*i)));
        }
        while (slot<SLOTS && modules[slot]) ++slot;
        if (slot==SLOTS) return "too many libraries";
        if (auto [r,n]=dir(9);n) { tls=reinterpret_cast<const uint64_t*>(base+r);*reinterpret_cast<uint32_t*>(tls[2])=uint32_t(slot); }
        for (uint32_t i=0;i<sections;++i) {
            const size_t s=table+40*i;const uint32_t flags=u32(s+36);
            mprotect(base+u32(s+12),(size_t(u32(s+8))+4095)&~size_t(4095),PROT_READ|(flags>>31?PROT_WRITE:0)|(flags>>29&1?PROT_EXEC:0));
        }
        modules[slot]=this;
        int32_t ok=0;
        if (start && (!enter([&]{ ok=reinterpret_cast<WIN int32_t(*)(void*,uint32_t,void*)>(base+start)(base,1,nullptr); }) || !ok)) return "it did not start";
        return {};
    }
    void* find(std::string_view name) const { for (auto& [n,r] : exports) if (n==name) return base+r;return nullptr; }

    static void* answer(const char* name) {
        if (more) for (auto& i : *more) if (!std::strcmp(i.name,name)) return i.to;
        for (auto& i : offered()) if (!std::strcmp(i.name,name)) return i.to;
        return missing_stub(name);
    }
};
/// The libraries' per-thread storage, on a thread's first call into one.
inline void attach_thread(Thread& t) {
    for (int i=0;i<SLOTS;++i) if (modules[i] && modules[i]->tls && !t.tls[i]) {
        const uint64_t* d=modules[i]->tls;const size_t n=d[1]-d[0],zeros=uint32_t(d[4])+64;
        if (posix_memalign(&t.tls[i],64,n+zeros)) std::abort();
        std::memcpy(t.tls[i],reinterpret_cast<void*>(d[0]),n);std::memset(static_cast<char*>(t.tls[i])+n,0,zeros);
        using Callback=WIN void(*)(void*,uint32_t,void*);
        if (auto* f=reinterpret_cast<Callback*>(d[3])) for (;*f;++f) (*f)(modules[i]->base,2,nullptr);
    }
}
/// `throw`: the type's name and, of a std::exception, its text.
inline WIN void thrown(void* object,const uint32_t* info) {
    std::string why="exception";
    for (auto* m : modules) if (m && reinterpret_cast<const uint8_t*>(info)>=m->base && reinterpret_cast<const uint8_t*>(info)<m->base+m->size) {
        const uint32_t list=info[3];bool standard=false;
        for (uint32_t i=0,n=m->at<uint32_t>(list);i<n;++i) {
            const std::string type=m->text(m->at<uint32_t>(m->at<uint32_t>(list+4+4*i)+4)+16);
            if (!i) why+=" "+type;
            standard|=type==".?AVexception@std@@";
        }
        if (standard) if (const char* s=reinterpret_cast<const Text*>(static_cast<const char*>(object)+8)->what) why+=std::string(": ")+s;
    }
    stop(why);
}
} // namespace winlib
