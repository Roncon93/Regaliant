#pragma once
// The rest of what XeSS's library asks of Windows (upscale_winlib.hpp has the common part): the
// C++ runtime's text streams, kept in memory, its locks, conditions and tasks, and the answers of
// a PC without the files, registry keys, displays and drivers the library looks for. The streams'
// layouts are those of Microsoft's open-source C++ library (github.com/microsoft/STL).
#include "upscale_winlib.hpp"

namespace wincpp {
using winlib::note;using winlib::stop;

// ---------------------------------------------------------------------------
// Streams. A stream object's first field leads to its table of offsets, whose second entry is
// where its shared part (`Ios`) is.

struct Buf;
struct Locale { void* unused;void* impl; };
struct Ios {
    void* vtable;size_t standard;int32_t state,except,flags,pad;int64_t precision,width;
    void* arrays;void* calls;Locale* locale;Buf* buf;void* tied;char fill;
};
static_assert(offsetof(Ios,locale)==0x40 && offsetof(Ios,buf)==0x48 && offsetof(Ios,fill)==0x58);
struct Buf {
    void** vtable;char* gfirst;char* pfirst;char** igfirst;char** ipfirst;char* gnext;char* pnext;char** ignext;char** ipnext;
    int32_t gcount,pcount;int32_t* igcount;int32_t* ipcount;Locale* locale;
    using Overflow=WIN int32_t(*)(Buf*,int32_t);using Get=WIN int32_t(*)(Buf*);using Put=WIN int64_t(*)(Buf*,const char*,int64_t);
    int32_t overflow(int32_t c) { return reinterpret_cast<Overflow>(vtable[3])(this,c); }
    int32_t underflow() { return reinterpret_cast<Get>(vtable[6])(this); }
    int32_t uflow() { return reinterpret_cast<Get>(vtable[7])(this); }
    int64_t put(const char* s,int64_t n) { return reinterpret_cast<Put>(vtable[9])(this,s,n); }
    int32_t sync() { return reinterpret_cast<Get>(vtable[13])(this); }
};
static_assert(offsetof(Buf,locale)==0x60);
inline Ios& ios(void* stream) { return *reinterpret_cast<Ios*>(static_cast<char*>(stream)+(*static_cast<const int32_t* const*>(stream))[1]); }
inline void put(void* stream,const char* s,size_t n) { Ios& i=ios(stream);if (!i.buf || i.buf->put(s,int64_t(n))!=int64_t(n)) i.state|=4; }
/// A number, by the stream's flags (its width is for one item).
inline void* number(void* stream,std::string s) {
    Ios& i=ios(stream);
    if (int64_t(s.size())<i.width) {
        const size_t more=size_t(i.width)-s.size();const int32_t side=i.flags&0x1c0;
        s.insert(side==0x40?s.size():side==0x100 && !s.empty() && (s[0]=='-' || s[0]=='+')?1:0,more,i.fill);
    }
    i.width=0;put(stream,s.data(),s.size());return stream;
}
inline std::string whole(Ios& i,uint64_t v,bool negative) {
    const int32_t base=i.flags&0xe00;char b[40];
    std::snprintf(b,sizeof b,base==0x800?(i.flags&4?"%llX":"%llx"):base==0x400?"%llo":"%llu",(unsigned long long)v);
    std::string s=b;
    if (i.flags&8 && base==0x800 && v) s.insert(0,i.flags&4?"0X":"0x");
    if (negative) s.insert(0,"-");else if (i.flags&0x20 && base!=0x800 && base!=0x400) s.insert(0,"+");
    return s;
}
template<class T> WIN void* put_number(void* stream,T v) {
    Ios& i=ios(stream);
    if constexpr (std::is_signed_v<T>) { if (v<0 && !(i.flags&0xc00)) return number(stream,whole(i,0-uint64_t(int64_t(v)),true)); }
    return number(stream,whole(i,uint64_t(std::make_unsigned_t<T>(v)),false));
}
inline WIN void* put_float(void* stream,float v) {
    Ios& i=ios(stream);const int32_t kind=i.flags&0x3000;char b[400];
    std::snprintf(b,sizeof b,kind==0x2000?"%.*f":kind==0x1000?"%.*e":"%.*g",int(i.precision),double(v));
    return number(stream,b);
}
inline WIN void* put_char(void* stream,char c) { put(stream,&c,1);return stream; }
inline WIN void* put_text(void* stream,const char* s,int64_t n) { put(stream,s,size_t(n));return stream; }
inline WIN void* put_stream_change(void* stream,WIN void*(*f)(void*)) { return f(stream); }
inline WIN void* put_ios_change(void* stream,WIN void*(*f)(Ios*)) { f(&ios(stream));return stream; }
inline WIN void* flush(void* stream) { if (Buf* b=ios(stream).buf) b->sync();return stream; }
inline WIN void set_precision(Ios* i,int64_t n) { i->precision=n; }
struct Manipulator { WIN void(*f)(Ios*,int64_t);int64_t n; };
inline WIN Manipulator* setprecision(Manipulator* out,int64_t n) { *out={set_precision,n};return out; }

inline void* none[16];
inline void init(Ios& i,Buf* b,bool standard) {
    i.standard=standard;i.state=b?0:4;i.except=0;i.flags=0x201;i.precision=6;i.width=0;i.arrays=i.calls=nullptr;
    i.locale=static_cast<Locale*>(winlib::w_calloc(1,sizeof(Locale)));i.buf=b;i.tied=nullptr;i.fill=' ';
}
// (A stream of its own, not part of a larger object, is not made here: the library has none.)
inline void base(int32_t whole_object) { if (whole_object) stop("a stream of a kind not known here"); }
inline WIN void* ostream_make(void* s,Buf* b,uint8_t standard,int32_t most) { base(most);init(ios(s),b,standard);return s; }
inline WIN void* istream_make(void* s,Buf* b,uint8_t standard,int32_t most) { base(most);static_cast<int64_t*>(s)[1]=0;init(ios(s),b,standard);return s; }
inline WIN void* iostream_make(void* s,Buf* b,int32_t most) { base(most);static_cast<int64_t*>(s)[1]=0;init(ios(s),b,false);return s; }
inline WIN void* ios_make(Ios* i) { i->vtable=none;i->locale=nullptr;return i; }
inline WIN void ios_end(Ios* i) { winlib::w_free(i->locale);i->locale=nullptr; }
inline WIN void setstate(Ios* i,int32_t s,uint8_t) { i->state|=s; }
inline WIN char widen(const Ios*,char c) { return c; }

inline WIN void buf_init(Buf* b) {
    b->igfirst=&b->gfirst;b->ipfirst=&b->pfirst;b->ignext=&b->gnext;b->ipnext=&b->pnext;b->igcount=&b->gcount;b->ipcount=&b->pcount;
    b->gfirst=b->pfirst=b->gnext=b->pnext=nullptr;b->gcount=b->pcount=0;
}
inline WIN Buf* buf_make(Buf* b) { buf_init(b);b->vtable=none;b->locale=static_cast<Locale*>(winlib::w_calloc(1,sizeof(Locale)));return b; }
inline WIN void buf_end(Buf* b) { winlib::w_free(b->locale);b->locale=nullptr; }
inline WIN char* buf_next(Buf* b) { --*b->ipcount;return (*b->ipnext)++; }
inline WIN int64_t buf_xsputn(Buf* b,const char* s,int64_t n) {
    int64_t done=0;
    while (done<n) {
        const int64_t room=*b->ipnext?*b->ipcount:0;
        if (room>0) { const int64_t k=std::min(room,n-done);std::memcpy(*b->ipnext,s+done,size_t(k));*b->ipnext+=k;*b->ipcount-=int32_t(k);done+=k; }
        else if (b->overflow(static_cast<unsigned char>(s[done]))==-1) break;
        else ++done;
    }
    return done;
}
inline WIN int64_t buf_xsgetn(Buf* b,char* d,int64_t n) {
    int64_t done=0;
    while (done<n) {
        const int64_t have=*b->ignext?*b->igcount:0;
        if (have>0) { const int64_t k=std::min(have,n-done);std::memcpy(d+done,*b->ignext,size_t(k));*b->ignext+=k;*b->igcount-=int32_t(k);done+=k; }
        else { const int32_t c=b->uflow();if (c==-1) break;d[done++]=char(c); }
    }
    return done;
}
inline WIN int32_t buf_uflow(Buf* b) { if (b->underflow()==-1) return -1;--*b->igcount;return static_cast<unsigned char>(*(*b->ignext)++); }
inline WIN int64_t buf_sputn(Buf* b,const char* s,int64_t n) { return b->put(s,n); }
inline WIN int32_t buf_sputc(Buf* b,char c) {
    if (*b->ipnext && *b->ipcount>0) { *buf_next(b)=c;return static_cast<unsigned char>(c); }
    return b->overflow(static_cast<unsigned char>(c));
}
inline WIN void* buf_setbuf(void* b,char*,int64_t) { return b; }
inline WIN int64_t buf_many(void*) { return 0; }
inline WIN char* buf_eback(Buf* b) { return *b->igfirst; }
inline WIN char* buf_gptr(Buf* b) { return *b->ignext; }
inline WIN char* buf_egptr(Buf* b) { return *b->ignext+*b->igcount; }
inline WIN char* buf_pbase(Buf* b) { return *b->ipfirst; }
inline WIN char* buf_pptr(Buf* b) { return *b->ipnext; }
inline WIN void* buf_locale(void*,Locale* out) { *out={};return out; }

/// `std::cerr`: its text goes to the notes.
inline WIN int64_t cerr_put(Buf*,const char* s,int64_t n) { note(std::string(s,size_t(n)));return n; }
inline WIN int32_t cerr_overflow(Buf*,int32_t c) { return c==-1?0:c; }
struct Cerr { const int32_t* offsets;Ios ios; };
inline Cerr& cerr() {
    static void* table[16];static const int32_t offsets[2]={0,int32_t(offsetof(Cerr,ios))};static Buf buf{};static Cerr c{};
    if (!c.offsets) {
        for (void*& f : table) f=reinterpret_cast<void*>(winlib::zero);
        table[3]=reinterpret_cast<void*>(cerr_overflow);table[9]=reinterpret_cast<void*>(cerr_put);
        buf_make(&buf);buf.vtable=table;c.offsets=offsets;c.ios.vtable=none;init(c.ios,&buf,true);
    }
    return c;
}

// ---------------------------------------------------------------------------
// Locks, conditions, events, tasks.

using winlib::Mtx;using winlib::Srw;
struct Critical { Srw lock;int32_t owner,count; };
inline WIN int32_t critical_init(Critical* c,uint32_t) { std::memset(static_cast<void*>(c),0,sizeof *c);return 1; }
inline WIN void critical_enter(Critical* c) {
    if (__atomic_load_n(&c->owner,__ATOMIC_RELAXED)==winlib::tid()) { ++c->count;return; }
    winlib::srw_lock(&c->lock);__atomic_store_n(&c->owner,winlib::tid(),__ATOMIC_RELAXED);c->count=1;
}
inline WIN void critical_leave(Critical* c) { if (--c->count==0) { __atomic_store_n(&c->owner,0,__ATOMIC_RELAXED);winlib::srw_unlock(&c->lock); } }
/// Readers take the lock alone too (none of the library's nests).
inline WIN int32_t mtx_owned(const Mtx* m) { return m->owner==winlib::tid(); }
/// A wait that may end for nothing, as C++'s may: its callers look again.
inline WIN int32_t condition_wait(void*,Mtx* m) { winlib::mtx_unlock(m);usleep(100);winlib::mtx_lock(m);return 0; }
inline WIN int32_t condition_timed(void* c,Mtx* m,const void*) { condition_wait(c,m);return 0; }
struct Event { std::atomic<int32_t> set;int32_t manual; };
inline WIN void* event_make(void*,int32_t manual,int32_t set,const void*) { auto* e=new Event;e->set=set;e->manual=manual;return e; }
inline WIN int32_t event_set(Event* e) { if (e) e->set=1;return 1; }
inline WIN int32_t event_reset(Event* e) { if (e) e->set=0;return 1; }
inline WIN uint32_t event_wait(Event* e,uint32_t ms,int32_t) {
    const uint64_t until=winlib::now(CLOCK_MONOTONIC)+uint64_t(ms)*1000000;
    for (;;) {
        int32_t one=1;
        if (e->manual?e->set.load()!=0:e->set.compare_exchange_strong(one,0)) return 0;
        if (ms!=UINT32_MAX && winlib::now(CLOCK_MONOTONIC)>=until) return 258;
        usleep(100);
    }
}
/// `std::call_once`: 0 not begun, 1 under way, 2 done.
inline WIN int32_t once_begin(std::atomic<uint64_t>* o,uint32_t,int32_t* pending,void**) {
    for (;;) {
        uint64_t e=0;
        if (o->compare_exchange_strong(e,1)) { *pending=1;return 1; }
        if (e==2) { *pending=0;return 1; }
        usleep(50);
    }
}
inline WIN int32_t once_end(std::atomic<uint64_t>* o,uint32_t flags,void*) { o->store(flags&4?0:2);return 1; }
/// A task is run at once, on the thread that asks for it.
struct Chore { void* work;WIN void(*run)(void*);void* data; };
inline WIN int32_t schedule(Chore* c) { c->run(c->data);return 0; }
/// `std::function<void()>`: what it holds is its last field; the callee ends it.
struct Function { void* space[7];void*** held; };
inline WIN void call_in_context(const void*,Function* f,uint8_t) {
    if (!f->held) return;
    reinterpret_cast<WIN void(*)(void*)>((*f->held)[2])(f->held);
    reinterpret_cast<WIN void(*)(void*,uint8_t)>((*f->held)[4])(f->held,reinterpret_cast<void*>(f->held)!=f);
    f->held=nullptr;
}
inline WIN void* zero8(void* p) { std::memset(p,0,8);return p; }
inline WIN void zero16(void* p) { std::memset(p,0,16); }
inline WIN void copy16(void* d,const void* s) { std::memcpy(d,s,16); }
inline WIN uint8_t is_set(void* const* p) { return *p!=nullptr; }
inline WIN void rethrow(const void*) { stop("an exception thrown again"); }

// ---------------------------------------------------------------------------
// Type information (`dynamic_cast`), as the compiler lays it out beside each virtual table.

inline winlib::Module* module_of(const void* p) {
    for (auto* m : winlib::modules) if (m && p>=m->base && p<m->base+m->size) return m;
    return nullptr;
}
inline WIN void* dynamic_cast_(char* object,int32_t,const void*,const char* target,int32_t) {
    if (!object) return nullptr;
    const int32_t* self=static_cast<const int32_t*>((*reinterpret_cast<void***>(object))[-1]);
    winlib::Module* m=module_of(self);
    if (!m) return nullptr;
    char* top=object-self[1]-(self[2]?*reinterpret_cast<int32_t*>(object-self[2]):0);
    const uint32_t classes=uint32_t(self[4]),n=m->at<uint32_t>(classes+8),list=m->at<uint32_t>(classes+12);
    for (uint32_t i=0;i<n;++i) {
        const uint32_t d=m->at<uint32_t>(list+4*i);
        if (std::strcmp(m->text(m->at<uint32_t>(d)+16),target+16)) continue;
        const int32_t member=m->at<int32_t>(d+8),table=m->at<int32_t>(d+12),entry=m->at<int32_t>(d+16);
        return top+member+(table>=0?table+*reinterpret_cast<int32_t*>(*reinterpret_cast<char**>(top+table)+entry):0);
    }
    return nullptr;
}
inline WIN int32_t type_compare(const char* a,const char* b) { return a==b?0:std::strcmp(a+9,b+9); }

// ---------------------------------------------------------------------------
// The PC it finds: no files, registry, displays or other drivers.

constexpr uint32_t NOT_FOUND=2;
inline thread_local uint32_t last_error=0;
inline WIN uint32_t get_last_error() { return last_error; }
inline WIN uint64_t absent() { last_error=NOT_FOUND;return 0; }
inline WIN uint64_t absent_handle() { last_error=NOT_FOUND;return UINT64_MAX; }
inline WIN uint32_t absent_code() { return NOT_FOUND; }
inline WIN uint32_t no_device() { return 13; }
inline WIN uint32_t no_dxgi(const void*,void** out) { if (out) *out=nullptr;return 0x80004005; }
inline WIN uint32_t invalid() { return UINT32_MAX; }
inline WIN void* heap() { return reinterpret_cast<void*>(1); }
inline WIN void* heap_alloc(void*,uint32_t flags,size_t n) { return flags&8?winlib::w_calloc(1,n):winlib::w_malloc(n); }
inline WIN int32_t heap_free(void*,uint32_t,void* p) { std::free(p);return 1; }
inline WIN uint32_t wide_name(char16_t* d,uint32_t n,const char16_t* s) {
    uint32_t l=0;while (s[l]) ++l;
    if (n<=l) return l+1;
    std::memcpy(d,s,2*l+2);return l;
}
/// The library that holds an address (by name: none).
inline WIN int32_t module_at(uint32_t flags,const void* p,void** out) {
    winlib::Module* m=flags&4?module_of(p):nullptr;
    if (out) *out=m?m->base:nullptr;
    if (!m) last_error=126;
    return m!=nullptr;
}
inline WIN uint32_t module_name_w(void*,char16_t* d,uint32_t n) { return wide_name(d,n,u"C:\\regaliant\\upscaler.dll"); }
inline WIN uint32_t folder_w(uint32_t n,char16_t* d) { return wide_name(d,n,u"C:\\regaliant"); }
inline WIN int32_t strip_name(char16_t* s) { char16_t* last=nullptr;for (char16_t* p=s;*p;++p) if (*p=='\\') last=p;if (last) *last=0;return last!=nullptr; }
inline WIN void system_info(uint32_t* s) { std::memset(s,0,48);reinterpret_cast<uint16_t*>(s)[0]=9;s[1]=4096;s[8]=uint32_t(sysconf(_SC_NPROCESSORS_ONLN));s[10]=65536; }
/// Vulkan's loader is the one library it is given, and Windows' own by name (the functions here).
constexpr uint64_t VULKAN=0x564b,WINDOWS=0x5749;
inline uint64_t known(std::string n) {
    for (char& c : n) c=char(std::tolower(static_cast<unsigned char>(c)));
    return n.ends_with("vulkan-1.dll")?VULKAN:n=="kernel32.dll" || n=="d3d12.dll" || n.starts_with("api-ms-win-core-")?WINDOWS:0;
}
inline WIN void* load_a(const char* n) { if (const uint64_t k=n?known(n):0) return reinterpret_cast<void*>(k);last_error=126;return winlib::no_library(n); }
inline WIN void* load_w(const char16_t* n) { if (const uint64_t k=n?known(winlib::narrow(n)):0) return reinterpret_cast<void*>(k);last_error=126;return winlib::no_library_w(n); }
const std::vector<winlib::Import>& offered();
inline WIN void* function(void* m,const char* n) {
    if (reinterpret_cast<uint64_t>(m)==VULKAN && n) return winlib::vulkan(n);
    if (reinterpret_cast<uint64_t>(m)==WINDOWS && reinterpret_cast<uint64_t>(n)>>16) {
        for (auto* t : {&offered(),&winlib::offered()}) for (auto& i : *t) if (!std::strcmp(i.name,n)) return i.to;
        note(std::string("asked for Windows' ")+n+" (not given)");
    }
    last_error=127;return nullptr;
}

inline WIN int32_t no_variable(void** d,size_t* n,const void*) { if (d) *d=nullptr;if (n) *n=0;return 0; }
inline WIN int32_t no_variable_w(size_t* got,char16_t* d,size_t n,const void*) { if (got) *got=0;if (d && n) *d=0;return 0; }
inline WIN int32_t vsprintf_s_(uint64_t o,char* d,size_t n,const char* f,void* l,const uint64_t* a) { const int32_t r=winlib::vsprintf_(o,d,n,f,l,a);return size_t(r)<n?r:-1; }
inline WIN int32_t vfprintf_(uint64_t,void*,const char* f,void*,const uint64_t* a) { const std::string s=winlib::format(f,a,false);note(s);return int32_t(s.size()); }
inline WIN size_t fwrite_(const void* p,size_t a,size_t b,void*) { note(std::string(static_cast<const char*>(p),a*b));return b; }
inline WIN void* standard_file(uint32_t i) { static uint64_t f[3];return &f[i%3]; }
inline WIN int32_t* errno_() { static thread_local int32_t e=0;return &e; }
inline WIN int32_t stricmp_(const char* a,const char* b) { return strcasecmp(a,b); }
inline WIN int32_t strncmp_(const char* a,const char* b,size_t n) { return std::strncmp(a,b,n); }
inline WIN int32_t strcpy_s_(char* d,size_t n,const char* s) { return winlib::w_strncpy_s(d,n,s,SIZE_MAX)==0?0:(*d=0,34); }
inline WIN int32_t strcat_s_(char* d,size_t n,const char* s) { const size_t l=strnlen(d,n);return l<n?strcpy_s_(d+l,n-l,s):22; }
inline WIN const char* strchr_(const char* s,int32_t c) { return std::strchr(s,c); }
inline WIN const void* memchr_(const void* s,int32_t c,size_t n) { return std::memchr(s,c,n); }
inline WIN const char16_t* wcschr_(const char16_t* s,char16_t c) { for (;;++s) { if (*s==c) return s;if (!*s) return nullptr; } }
inline WIN const char16_t* wcsrchr_(const char16_t* s,char16_t c) { const char16_t* r=nullptr;for (;;++s) { if (*s==c) r=s;if (!*s) return r; } }
inline WIN const char16_t* wcsstr_(const char16_t* s,const char16_t* w) { const std::u16string_view a(s),b(w);const size_t p=a.find(b);return p==a.npos?nullptr:s+p; }
inline WIN int32_t splitpath(const char* p,char* drive,size_t nd,char* folder,size_t nf,char* name,size_t nn,char* ext,size_t ne) {
    std::string s=p?p:"",part[4];
    if (s.size()>1 && s[1]==':') { part[0]=s.substr(0,2);s.erase(0,2); }
    if (const size_t c=s.find_last_of("\\/");c!=s.npos) { part[1]=s.substr(0,c+1);s.erase(0,c+1); }
    if (const size_t c=s.rfind('.');c!=s.npos) { part[3]=s.substr(c);s.erase(c); }
    part[2]=s;
    char* to[4]={drive,folder,name,ext};const size_t room[4]={nd,nf,nn,ne};
    for (int i=0;i<4;++i) if (to[i] && room[i]) winlib::w_strncpy_s(to[i],room[i],part[i].c_str(),SIZE_MAX);
    return 0;
}
inline WIN int32_t atoi_(const char* s) { return std::atoi(s); }
inline WIN double atof_(const char* s) { return std::atof(s); }
inline WIN const char* no_text(int32_t) { return "unknown error"; }
inline WIN int64_t time_ticks() { return int64_t(winlib::now(CLOCK_REALTIME)/100); }
inline WIN int64_t perf_counter() { return int64_t(winlib::now(CLOCK_MONOTONIC)/100); }
inline WIN int64_t perf_frequency() { return 10000000; }
inline WIN uint32_t code_page() { return 65001; }

// ---------------------------------------------------------------------------
// Direct3D's reader of root signatures (a shader's binding table, the `RTS0` part of a shader
// container), which XeSS uses for its Vulkan shaders too. No other part of Direct3D is offered.

struct RootSignature {
    struct Range { uint32_t type,count,first,space,offset; };
    struct Parameter { uint32_t type,pad;union { struct { uint32_t count,pad2;const Range* ranges; } table;uint32_t values[4]; };uint32_t visibility,pad3; };
    struct Sampler { uint32_t values[13]; };
    struct Desc { uint32_t parameters,pad;const Parameter* first;uint32_t samplers,pad2;const Sampler* sampler;uint32_t flags; };
    static_assert(sizeof(Range)==20 && sizeof(Parameter)==32 && sizeof(Sampler)==52 && sizeof(Desc)==40);
    void** vtable;std::atomic<uint32_t> users{1};Desc desc{};
    std::vector<Parameter> parameters;std::vector<std::vector<Range>> ranges;std::vector<Sampler> samplers;

    static WIN uint32_t query(RootSignature* s,const void*,void** out) { ++s->users;*out=s;return 0; }
    static WIN uint32_t add(RootSignature* s) { return ++s->users; }
    static WIN uint32_t release(RootSignature* s) { const uint32_t n=--s->users;if (!n) delete s;return n; }
    static WIN const Desc* get(RootSignature* s) { return &s->desc; }
    bool read(const uint8_t* d,size_t size) {
        bool good=true;
        const auto u=[&](size_t o){ uint32_t v=0;if (o+4<=size) std::memcpy(&v,d+o,4);else good=false;return v; };
        if (u(0)!=0x43425844) return false; // DXBC
        size_t at=0;
        for (uint32_t i=0,n=std::min(u(28),64u);i<n;++i) if (const uint32_t o=u(32+4*i);u(o)==0x30535452) at=o+8; // RTS0
        if (!at) return false;
        const uint32_t version=u(at),n=u(at+4),list=u(at+8),sn=u(at+12),slist=u(at+16);
        if (version<1 || version>2 || n>64 || sn>2048) return false;
        desc.flags=u(at+20);ranges.resize(n);
        for (uint32_t i=0;i<n;++i) {
            const size_t o=at+list+12*i,p=at+u(o+8);Parameter x{};x.type=u(o);x.visibility=u(o+4);
            if (!x.type) {
                const uint32_t count=u(p),step=version==1?20:24;const size_t from=at+u(p+4);
                if (count>1024) return false;
                for (uint32_t k=0;k<count;++k) ranges[i].push_back({u(from+step*k),u(from+step*k+4),u(from+step*k+8),u(from+step*k+12),u(from+step*k+step-4)});
                x.table.count=count;x.table.ranges=ranges[i].data();
            } else { x.values[0]=u(p);x.values[1]=u(p+4);if (x.type==1) x.values[2]=u(p+8); }
            parameters.push_back(x);
        }
        for (uint32_t i=0;i<sn;++i) { Sampler x;for (int k=0;k<13;++k) x.values[k]=u(at+slist+52*i+4*k);samplers.push_back(x); }
        desc.parameters=n;desc.first=parameters.data();desc.samplers=sn;desc.sampler=samplers.data();
        return good;
    }
};
inline WIN uint32_t read_root_signature(const void* data,size_t size,const void*,void** out) {
    static void* table[]={reinterpret_cast<void*>(RootSignature::query),reinterpret_cast<void*>(RootSignature::add),reinterpret_cast<void*>(RootSignature::release),reinterpret_cast<void*>(RootSignature::get)};
    auto* s=new RootSignature;s->vtable=table;
    if (!s->read(static_cast<const uint8_t*>(data),size)) { delete s;*out=nullptr;return 0x80070057; }
    *out=s;return 0;
}

inline const std::vector<winlib::Import>& offered() {
#define TO(n,f) {n,reinterpret_cast<void*>(f)}
#define OUT "?$basic_ostream@DU?$char_traits@D@std@@@std@@"
#define BUF "?$basic_streambuf@DU?$char_traits@D@std@@@std@@"
#define IOS "?$basic_ios@DU?$char_traits@D@std@@@std@@"
    static const std::vector<winlib::Import> t={
        TO("??0" OUT "QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",ostream_make),TO("??1" OUT "UEAA@XZ",winlib::nothing),
        TO("??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",istream_make),TO("??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",winlib::nothing),
        TO("??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z",iostream_make),TO("??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ",winlib::nothing),
        TO("??0" IOS "IEAA@XZ",ios_make),TO("??1" IOS "UEAA@XZ",ios_end),TO("?setstate@" IOS "QEAAXH_N@Z",setstate),TO("?widen@" IOS "QEBADD@Z",widen),
        TO("??6" OUT "QEAAAEAV01@_J@Z",put_number<int64_t>),TO("??6" OUT "QEAAAEAV01@_K@Z",put_number<uint64_t>),TO("??6" OUT "QEAAAEAV01@I@Z",put_number<uint32_t>),
        TO("??6" OUT "QEAAAEAV01@K@Z",put_number<uint32_t>),TO("??6" OUT "QEAAAEAV01@H@Z",put_number<int32_t>),TO("??6" OUT "QEAAAEAV01@M@Z",put_float),
        TO("??6" OUT "QEAAAEAV01@P6AAEAVios_base@1@AEAV21@@Z@Z",put_ios_change),TO("??6" OUT "QEAAAEAV01@P6AAEAV01@AEAV01@@Z@Z",put_stream_change),
        TO("?write@" OUT "QEAAAEAV12@PEBD_J@Z",put_text),TO("?put@" OUT "QEAAAEAV12@D@Z",put_char),TO("?flush@" OUT "QEAAAEAV12@XZ",flush),TO("?_Osfx@" OUT "QEAAXXZ",winlib::nothing),
        TO("?setprecision@std@@YA?AU?$_Smanip@_J@1@_J@Z",setprecision),TO("?cerr@std@@3V?$basic_ostream@DU?$char_traits@D@std@@@1@A",&cerr()),TO("?uncaught_exception@std@@YA_NXZ",winlib::zero),
        TO("??0" BUF "IEAA@XZ",buf_make),TO("??1" BUF "UEAA@XZ",buf_end),TO("?_Init@" BUF "IEAAXXZ",buf_init),
        TO("?sputc@" BUF "QEAAHD@Z",buf_sputc),TO("?sputn@" BUF "QEAA_JPEBD_J@Z",buf_sputn),TO("?_Pninc@" BUF "IEAAPEADXZ",buf_next),
        TO("?_Lock@" BUF "UEAAXXZ",winlib::nothing),TO("?_Unlock@" BUF "UEAAXXZ",winlib::nothing),TO("?imbue@" BUF "MEAAXAEBVlocale@2@@Z",winlib::nothing),
        TO("?setbuf@" BUF "MEAAPEAV12@PEAD_J@Z",buf_setbuf),TO("?showmanyc@" BUF "MEAA_JXZ",buf_many),TO("?sync@" BUF "MEAAHXZ",winlib::zero),
        TO("?uflow@" BUF "MEAAHXZ",buf_uflow),TO("?xsgetn@" BUF "MEAA_JPEAD_J@Z",buf_xsgetn),TO("?xsputn@" BUF "MEAA_JPEBD_J@Z",buf_xsputn),
        TO("?eback@" BUF "IEBAPEADXZ",buf_eback),TO("?gptr@" BUF "IEBAPEADXZ",buf_gptr),TO("?egptr@" BUF "IEBAPEADXZ",buf_egptr),
        TO("?pbase@" BUF "IEBAPEADXZ",buf_pbase),TO("?pptr@" BUF "IEBAPEADXZ",buf_pptr),TO("?getloc@" BUF "QEBA?AVlocale@2@XZ",buf_locale),
        TO("?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z",absent),TO("?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z",absent),
        TO("?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A",&winlib::locale_ids[1]),TO("?id@?$codecvt@_WDU_Mbstatet@@@std@@2V0locale@2@A",&winlib::locale_ids[3]),
        TO("??0_Lockit@std@@QEAA@H@Z",zero8),TO("??1_Lockit@std@@QEAA@XZ",winlib::nothing),
        TO("?_Xout_of_range@std@@YAXPEBD@Z",winlib::throw_text),TO("?_Xbad_function_call@std@@YAXXZ",winlib::terminated),TO("?_Throw_C_error@std@@YAXH@Z",winlib::throw_number),
        TO("?_Syserror_map@std@@YAPEBDH@Z",no_text),TO("?_Winerror_map@std@@YAHH@Z",winlib::zero),
        TO("_Xtime_get_ticks",time_ticks),TO("_Query_perf_counter",perf_counter),TO("_Query_perf_frequency",perf_frequency),
        TO("_Mtx_current_owns",mtx_owned),TO("_Cnd_init_in_situ",zero8),TO("_Cnd_destroy_in_situ",winlib::nothing),TO("_Cnd_wait",condition_wait),TO("_Cnd_timedwait",condition_timed),
        TO("_Cnd_broadcast",winlib::zero),TO("_Cnd_register_at_thread_exit",winlib::nothing),TO("_Cnd_unregister_at_thread_exit",winlib::nothing),
        TO("?__ExceptionPtrCreate@@YAXPEAX@Z",zero16),TO("?__ExceptionPtrDestroy@@YAXPEAX@Z",winlib::nothing),TO("?__ExceptionPtrCopy@@YAXPEAXPEBX@Z",copy16),
        TO("?__ExceptionPtrAssign@@YAXPEAXPEBX@Z",copy16),TO("?__ExceptionPtrToBool@@YA_NPEBX@Z",is_set),TO("?__ExceptionPtrCurrentException@@YAXPEAX@Z",zero16),
        TO("?__ExceptionPtrRethrow@@YAXPEBX@Z",rethrow),TO("?_Rethrow_future_exception@std@@YAXVexception_ptr@1@@Z",rethrow),
        TO("?_Schedule_chore@details@Concurrency@@YAHPEAU_Threadpool_chore@12@@Z",schedule),TO("?_Release_chore@details@Concurrency@@YAXPEAU_Threadpool_chore@12@@Z",winlib::nothing),
        TO("?GetCurrentThreadId@platform@details@Concurrency@@YAJXZ",winlib::thread_id),TO("?_CallInContext@_ContextCallback@details@Concurrency@@QEBAXV?$function@$$A6AXXZ@std@@_N@Z",call_in_context),
        TO("?_Reset@_ContextCallback@details@Concurrency@@AEAAXXZ",winlib::nothing),TO("?_Capture@_ContextCallback@details@Concurrency@@AEAAXXZ",winlib::nothing),
        TO("??0task_continuation_context@Concurrency@@AEAA@XZ",zero8),TO("?_ReportUnobservedException@details@Concurrency@@YAXXZ",winlib::terminated),
        TO("?_LogScheduleTask@_TaskEventLogger@details@Concurrency@@QEAAX_N@Z",winlib::nothing),TO("?_LogCancelTask@_TaskEventLogger@details@Concurrency@@QEAAXXZ",winlib::nothing),
        TO("?_LogTaskCompleted@_TaskEventLogger@details@Concurrency@@QEAAXXZ",winlib::nothing),TO("?_LogTaskExecutionCompleted@_TaskEventLogger@details@Concurrency@@QEAAXXZ",winlib::nothing),
        TO("?_LogWorkItemStarted@_TaskEventLogger@details@Concurrency@@QEAAXXZ",winlib::nothing),TO("?_LogWorkItemCompleted@_TaskEventLogger@details@Concurrency@@QEAAXXZ",winlib::nothing),
        // Windows' own.
        TO("AcquireSRWLockShared",winlib::srw_lock),TO("ReleaseSRWLockShared",winlib::srw_unlock),TO("TryAcquireSRWLockShared",winlib::srw_try),
        TO("InitializeCriticalSectionAndSpinCount",critical_init),TO("EnterCriticalSection",critical_enter),TO("LeaveCriticalSection",critical_leave),TO("DeleteCriticalSection",winlib::nothing),
        TO("CreateEventW",event_make),TO("SetEvent",event_set),TO("ResetEvent",event_reset),TO("WaitForSingleObjectEx",event_wait),TO("CloseHandle",winlib::one),
        TO("InitOnceBeginInitialize",once_begin),TO("InitOnceComplete",once_end),TO("GetSystemInfo",system_info),TO("GetLastError",get_last_error),
        TO("GetProcessHeap",heap),TO("HeapAlloc",heap_alloc),TO("HeapFree",heap_free),TO("LocalFree",winlib::zero),TO("FormatMessageA",winlib::zero),
        TO("LoadLibraryA",load_a),TO("LoadLibraryExA",load_a),TO("GetModuleHandleA",load_a),TO("LoadLibraryW",load_w),TO("LoadLibraryExW",load_w),TO("GetModuleHandleW",load_w),
        TO("GetProcAddress",function),TO("GetModuleHandleExA",module_at),TO("GetModuleHandleExW",module_at),TO("GetModuleFileNameW",module_name_w),
        TO("K32GetModuleFileNameExW",absent),TO("K32EnumProcessModules",absent),TO("PathRemoveFileSpecW",strip_name),TO("GetCurrentDirectoryW",folder_w),TO("GetTempPathW",absent),
        TO("RegOpenKeyExA",absent_code),TO("RegGetValueA",absent_code),TO("RegQueryInfoKeyA",absent_code),TO("RegEnumKeyExA",absent_code),TO("RegCloseKey",winlib::zero),
        TO("CM_Locate_DevNodeW",no_device),TO("CM_Get_Device_ID_List_SizeW",no_device),TO("CM_Get_Device_ID_ListW",no_device),TO("CM_Get_DevNode_PropertyW",no_device),TO("CM_MapCrToWin32Err",absent_code),
        TO("D3D12CreateRootSignatureDeserializer",read_root_signature),TO("SetupGetInfDriverStoreLocationW",absent),TO("CreateDXGIFactory1",no_dxgi),
        TO("CreateFileW",absent_handle),TO("FindFirstFileExW",absent_handle),TO("GetFileAttributesW",invalid),TO("GetFileAttributesExW",absent),TO("GetFullPathNameW",absent),TO("AreFileApisANSI",winlib::one),
        TO("fopen",absent),TO("fclose",winlib::zero),TO("fflush",winlib::zero),TO("fwrite",fwrite_),TO("setvbuf",winlib::zero),TO("_waccess",invalid),TO("__acrt_iob_func",standard_file),
        TO("__stdio_common_vsprintf_s",vsprintf_s_),TO("__stdio_common_vfprintf",vfprintf_),TO("_errno",errno_),TO("___lc_codepage_func",code_page),
        TO("getenv",winlib::zero),TO("_dupenv_s",no_variable),TO("_wgetenv_s",no_variable_w),TO("_crt_at_quick_exit",winlib::zero),
        TO("terminate",winlib::terminated),TO("abort",winlib::terminated),TO("_invalid_parameter_noinfo",winlib::nothing),TO("_invalid_parameter_noinfo_noreturn",winlib::terminated),
        TO("_stricmp",stricmp_),TO("strncmp",strncmp_),TO("strcpy_s",strcpy_s_),TO("strcat_s",strcat_s_),TO("strchr",strchr_),TO("memchr",memchr_),
        TO("wcschr",wcschr_),TO("wcsrchr",wcsrchr_),TO("wcsstr",wcsstr_),TO("_splitpath_s",splitpath),TO("atoi",atoi_),TO("atof",atof_),TO("ceilf",winlib::f1<ceilf>),
        TO("__RTDynamicCast",dynamic_cast_),TO("__std_type_info_compare",type_compare),
    };
#undef TO
#undef OUT
#undef BUF
#undef IOS
    return t;
}
} // namespace wincpp
