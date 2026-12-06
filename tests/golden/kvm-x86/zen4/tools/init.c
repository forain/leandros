#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <stdint.h>
#include <cpuid.h>
static void cp(unsigned l,unsigned s){ unsigned a,b,c,d; __cpuid_count(l,s,a,b,c,d); printf("cpuid %08x idx %02x: eax=%08x ebx=%08x ecx=%08x edx=%08x\n",l,s,a,b,c,d);}
#include <sys/stat.h>
#include <sys/sysmacros.h>
static void grepf(const char*f,const char*pre){ FILE*x=fopen(f,"r"); char l[8192]; if(!x){printf("%s: n/a\n",f);return;} while(fgets(l,sizeof l,x)) if(!strncmp(l,pre,strlen(pre))){fputs(l,stdout);break;} fclose(x);}
static int mf=-1;
static void msr(const char*n,uint32_t r){ uint64_t v; if(mf<0||pread(mf,&v,8,r)!=8) printf("msr %08x %s: unreadable (#GP)\n",r,n); else printf("msr %08x %s = %016llx\n",r,n,(unsigned long long)v);}
int main(){
  mount("devtmpfs","/dev","devtmpfs",0,0); mount("proc","/proc","proc",0,0); mount("sysfs","/sys","sysfs",0,0);
  printf("=== NESTED PROBE BEGIN\n");
  unsigned a,b,c,d; __cpuid(0,a,b,c,d); printf("max basic leaf %x\n",a);
  for(unsigned l=0;l<=a&&l<0x20;l++){ if(l==4||l==7||l==0xb||l==0xd){ for(unsigned s=0;s<5;s++) cp(l,s);} else cp(l,0);}
  cp(0x40000000,0); cp(0x40000001,0);
  __cpuid(0x80000000,a,b,c,d); printf("max ext leaf %x\n",a);
  for(unsigned l=0x80000000;l<=a&&l<0x80000030;l++){ if(l==0x8000001d){for(unsigned s=0;s<5;s++)cp(l,s);} else cp(l,0);}
  mknod("/dev/cpu0msr",S_IFCHR|0600,makedev(202,0));
  mf=open("/dev/cpu/0/msr",O_RDONLY); if(mf<0) mf=open("/dev/cpu0msr",O_RDONLY);
  msr("EFER",0xc0000080); msr("VM_CR",0xc0010114); msr("VM_HSAVE_PA",0xc0010117); msr("SVM_KEY",0xc0010118);
  msr("HWCR",0xc0010015); msr("TSC_RATIO",0xc0010104); msr("PATCH_LEVEL",0x8b); msr("SPEC_CTRL",0x48);
  msr("VIRT_SPEC_CTRL",0xc001011f); msr("DE_CFG",0xc0011029); msr("PAT",0x277); msr("TSC_AUX",0xc0000103);
  msr("OSVW_ID_LENGTH",0xc0010140); msr("OSVW_STATUS",0xc0010141); msr("MTRRcap",0xfe); msr("APIC_BASE",0x1b);

  printf("--- /proc/cpuinfo (cpu0 flags)\n"); grepf("/proc/cpuinfo","model name"); grepf("/proc/cpuinfo","cpu family"); grepf("/proc/cpuinfo","model	"); grepf("/proc/cpuinfo","stepping"); grepf("/proc/cpuinfo","microcode"); grepf("/proc/cpuinfo","flags"); grepf("/proc/cpuinfo","bugs"); grepf("/proc/cpuinfo","siblings");
  printf("--- ls /dev/kvm\n"); {struct stat st; printf("/dev/kvm %s\n", stat("/dev/kvm",&st)?"absent":"present");}
  printf("=== NESTED PROBE END\n");
  sync(); reboot(RB_POWER_OFF); return 0; }
