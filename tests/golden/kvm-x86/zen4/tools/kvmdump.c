#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <sys/ioctl.h>
#include <cpuid.h>
#include <linux/kvm.h>
#include "caps.h"
static void raw(unsigned leaf, unsigned sub){ unsigned a,b,c,d; __cpuid_count(leaf,sub,a,b,c,d); printf("raw %08x %02x: eax=%08x ebx=%08x ecx=%08x edx=%08x\n",leaf,sub,a,b,c,d); }
int main(int argc,char**argv){
  int mode = argc>1?atoi(argv[1]):0;
  if(mode==0){ /* raw host cpuid walk */
    unsigned a,b,c,d; __cpuid(0,a,b,c,d); unsigned max=a;
    for(unsigned l=0;l<=max&&l<0x20;l++){ if(l==4||l==7||l==0xb||l==0xd||l==0x1f||l==0x10||l==0xf){ for(unsigned s=0;s<8;s++) raw(l,s);} else raw(l,0);}
    raw(0x40000000,0);
    __cpuid(0x80000000,a,b,c,d); max=a;
    for(unsigned l=0x80000000;l<=max&&l<0x80000030;l++){ if(l==0x8000001d){ for(unsigned s=0;s<6;s++) raw(l,s);} else raw(l,0);}
    return 0; }
  int kvm=open("/dev/kvm",O_RDWR); if(kvm<0){perror("kvm");return 1;}
  printf("api_version %d\n",ioctl(kvm,KVM_GET_API_VERSION,0));
  int vm=ioctl(kvm,KVM_CREATE_VM,0);
  printf("# caps (system fd / vm fd)\n");
  for(int i=0;capt[i].n;i++){ int s=ioctl(kvm,KVM_CHECK_EXTENSION,capt[i].v); int v=ioctl(vm,KVM_CHECK_EXTENSION,capt[i].v); if(s!=v) printf("%s %d (vm %d)\n",capt[i].n,s,v); else printf("%s %d\n",capt[i].n,s);}
  printf("# KVM_GET_SUPPORTED_CPUID\n");
  { int n=256; struct kvm_cpuid2*p=calloc(1,sizeof*p+n*sizeof(struct kvm_cpuid_entry2)); p->nent=n;
    if(ioctl(kvm,KVM_GET_SUPPORTED_CPUID,p)<0) perror("supcpuid"); else for(unsigned i=0;i<p->nent;i++){ struct kvm_cpuid_entry2*e=&p->entries[i];
      printf("cpuid %08x idx %02x flags %x: eax=%08x ebx=%08x ecx=%08x edx=%08x\n",e->function,e->index,e->flags,e->eax,e->ebx,e->ecx,e->edx);} }
  printf("# KVM_GET_EMULATED_CPUID\n");
  { int n=64; struct kvm_cpuid2*p=calloc(1,sizeof*p+n*sizeof(struct kvm_cpuid_entry2)); p->nent=n;
    if(ioctl(kvm,KVM_GET_EMULATED_CPUID,p)<0) perror("emucpuid"); else for(unsigned i=0;i<p->nent;i++){ struct kvm_cpuid_entry2*e=&p->entries[i];
      printf("cpuid %08x idx %02x flags %x: eax=%08x ebx=%08x ecx=%08x edx=%08x\n",e->function,e->index,e->flags,e->eax,e->ebx,e->ecx,e->edx);} }
  printf("# KVM_GET_MSR_INDEX_LIST\n");
  { struct kvm_msr_list*l=calloc(1,sizeof*l+4*4096); l->nmsrs=4096; if(ioctl(kvm,KVM_GET_MSR_INDEX_LIST,l)<0) perror("msrlist"); else for(unsigned i=0;i<l->nmsrs;i++) printf("msr %08x\n",l->indices[i]); }
  printf("# KVM_GET_MSR_FEATURE_INDEX_LIST (index = value)\n");
  { struct kvm_msr_list*l=calloc(1,sizeof*l+4*4096); l->nmsrs=4096; if(ioctl(kvm,KVM_GET_MSR_FEATURE_INDEX_LIST,l)<0) perror("featlist"); else for(unsigned i=0;i<l->nmsrs;i++){
      struct { struct kvm_msrs h; struct kvm_msr_entry e; } m={0}; m.h.nmsrs=1; m.e.index=l->indices[i]; int r=ioctl(kvm,KVM_GET_MSRS,&m);
      if(r==1) printf("featmsr %08x = %016llx\n",l->indices[i],(unsigned long long)m.e.data); else printf("featmsr %08x = (unreadable)\n",l->indices[i]); } }
  return 0; }
