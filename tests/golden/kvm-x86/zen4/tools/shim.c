#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/syscall.h>
#include <sys/ioctl.h>
#include <linux/kvm.h>
#include "tab.h"
static FILE *lg; static unsigned long nrun;
static const char *nm(unsigned long c){ for(int i=0;tab[i].n;i++) if(tab[i].c==c) return tab[i].n; return 0; }
static void hex(const unsigned char*p,size_t n){ for(size_t i=0;i<n;i++) fprintf(lg,"%02x",p[i]); }
/* variable-length: return byte length of the buffer for cmd, 0 = use _IOC_SIZE */
static size_t vlen(unsigned long c, void*a){
  unsigned n;
  switch(c){
  case KVM_SET_CPUID2: case KVM_GET_CPUID2: case KVM_GET_SUPPORTED_CPUID: case KVM_GET_EMULATED_CPUID:
    n=*(unsigned*)a; if(n>4096)n=4096; return 8+n*40;
  case KVM_GET_MSRS: case KVM_SET_MSRS: ;
    n=*(unsigned*)a; if(n>4096)n=4096; return 8+n*16;
  case KVM_GET_MSR_INDEX_LIST: case KVM_GET_MSR_FEATURE_INDEX_LIST:
    n=*(unsigned*)a; if(n>4096)n=4096; return 4+n*4;
  case KVM_SET_GSI_ROUTING:
    n=*(unsigned*)a; if(n>8192)n=8192; return 8+n*48;
  }
  return 0;
}
int ioctl(int fd, unsigned long req, ...){
  static int (*real)(int,unsigned long,...);
  if(!real) real=dlsym(RTLD_NEXT,"ioctl");
  va_list ap; va_start(ap,req); void*arg=va_arg(ap,void*); va_end(ap);
  if(!lg){ const char*p=getenv("KVMSHIM_OUT"); lg=fopen(p?p:"/dev/null","a"); setvbuf(lg,0,_IOFBF,1<<16); }
  const char*name=nm(req);
  if(req==KVM_RUN){ static __thread int seen; if(!seen){seen=1; fprintf(lg,"%ld fd=%d KVM_RUN first-on-thread\n",syscall(SYS_gettid),fd); fflush(lg);} __atomic_add_fetch(&nrun,1,__ATOMIC_RELAXED); return real(fd,req,arg); }
  if(!name || _IOC_TYPE(req)!=KVMIO) return real(fd,req,arg);
  size_t sz=_IOC_SIZE(req), dir=_IOC_DIR(req);
  size_t v=(dir&&arg&&((unsigned long)arg>4096))?vlen(req,arg):0; if(v) sz=v;
  unsigned char in[1<<17]; int hin=0;
  if(sz>sizeof in) sz=sizeof in;
  int ptrarg = dir && arg && sz;
  char head[256];
  long tid=syscall(SYS_gettid);
  if(ptrarg && (dir&_IOC_WRITE)){ memcpy(in,arg,sz); hin=1; }
  int r=real(fd,req,arg); int e=errno;
  flockfile(lg);
  fprintf(lg,"%ld fd=%d %s",tid,fd,name);
  if(!ptrarg) fprintf(lg," arg=0x%lx",(unsigned long)arg);
  if(hin){ fprintf(lg," in="); hex(in,sz); }
  fprintf(lg," ret=%d",r); if(r<0) fprintf(lg," errno=%d",e);
  if((r>=0||e==E2BIG) && ptrarg && (dir&_IOC_READ)){ size_t s2=sz; if(v) s2=vlen(req,arg)?vlen(req,arg):sz; if(s2>sizeof in) s2=sizeof in; fprintf(lg," out="); hex(arg,s2);}
  fputc('\n',lg); fflush(lg); funlockfile(lg);
  errno=e; return r;
}
__attribute__((destructor)) static void fin(void){ if(lg){ fprintf(lg,"0 KVM_RUN_TOTAL %lu\n",nrun); fflush(lg);} }
