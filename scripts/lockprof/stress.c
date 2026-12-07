// stress.c MODE N SECS : parallel kernel stress. prints ops/s.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <time.h>
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec+t.tv_nsec*1e-9;}
static double T;
static long big_sz=1<<30;
static void *mm_thread(void*a){ // anon mmap/touch/munmap
  long ops=0; size_t sz=16<<20;
  while(now()<T){char*p=mmap(0,sz,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    for(size_t i=0;i<sz;i+=4096)p[i]=1; munmap(p,sz); ops+=sz/4096;}
  return (void*)ops;}
static long run_threads(void*(*f)(void*),int n){
  pthread_t th[256]; long tot=0;
  for(int i=0;i<n;i++)pthread_create(&th[i],0,f,0);
  for(int i=0;i<n;i++){void*r;pthread_join(th[i],&r);tot+=(long)r;}
  return tot;}
static long mm_procs(int n){ // n processes each own aspace doing anon faults
  int fd[2];pipe(fd);
  for(int i=0;i<n;i++)if(!fork()){long o=(long)mm_thread(0);write(fd[1],&o,8);_exit(0);}
  long tot=0;for(int i=0;i<n;i++){long o;read(fd[0],&o,8);tot+=o;wait(0);}return tot;}
static long fork_exec(int n){
  int fd[2];pipe(fd);
  for(int i=0;i<n;i++)if(!fork()){long o=0;while(now()<T){pid_t p=fork();if(!p){execl("/bin/true","true",(char*)0);_exit(1);}waitpid(p,0,0);o++;}write(fd[1],&o,8);_exit(0);}
  long tot=0;for(int i=0;i<n;i++){long o;read(fd[0],&o,8);tot+=o;wait(0);}return tot;}
static long filefault(int n){ // each proc maps same file, touches all pages, unmap, repeat
  int fd[2];pipe(fd);
  for(int i=0;i<n;i++)if(!fork()){long o=0;int f=open("/usr/lib/libLLVM.so.22.1",O_RDONLY);if(f<0)f=open("/opt/rust/lib/librustc_driver.so",O_RDONLY);
    struct stat st;fstat(f,&st);size_t sz=st.st_size>(256<<20)?(256<<20):st.st_size;
    while(now()<T){char*p=mmap(0,sz,PROT_READ,MAP_PRIVATE,f,0);volatile char c=0;for(size_t k=0;k<sz;k+=4096){c+=p[k];o++;}munmap(p,sz);}
    write(fd[1],&o,8);_exit(0);}
  long tot=0;for(int i=0;i<n;i++){long o;read(fd[0],&o,8);tot+=o;wait(0);}return tot;}
static long cow(int n){ // parent 256MB dirty, children fork+touch half
  size_t sz=256<<20;char*p=mmap(0,sz,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);for(size_t i=0;i<sz;i+=4096)p[i]=1;
  int fd[2];pipe(fd);
  for(int i=0;i<n;i++)if(!fork()){long o=0;while(now()<T){pid_t c=fork();if(!c){for(size_t k=0;k<sz/4;k+=4096)p[k]=2;_exit(0);}waitpid(c,0,0);o+=sz/4/4096;}write(fd[1],&o,8);_exit(0);}
  long tot=0;for(int i=0;i<n;i++){long o;read(fd[0],&o,8);tot+=o;wait(0);}return tot;}
static pthread_mutex_t mu=PTHREAD_MUTEX_INITIALIZER;
static void *futex_thread(void*a){long o=0;while(now()<T){pthread_mutex_lock(&mu);for(volatile int k=0;k<50;k++);pthread_mutex_unlock(&mu);o++;}return (void*)o;}
static void *stat_thread(void*a){long o=0;struct stat st;while(now()<T){stat("/usr/bin/gcc",&st);stat("/opt/rust/bin/rustc",&st);o+=2;}return (void*)o;}
int main(int c,char**v){
  const char*m=v[1];int n=atoi(v[2]);double secs=atof(v[3]);double t0=now();T=t0+secs;long ops=0;
  if(!strcmp(m,"mmthr"))ops=run_threads(mm_thread,n);
  else if(!strcmp(m,"mmproc"))ops=mm_procs(n);
  else if(!strcmp(m,"forkexec"))ops=fork_exec(n);
  else if(!strcmp(m,"filefault"))ops=filefault(n);
  else if(!strcmp(m,"cow"))ops=cow(n);
  else if(!strcmp(m,"futex"))ops=run_threads(futex_thread,n);
  else if(!strcmp(m,"stat"))ops=run_threads(stat_thread,n);
  double dt=now()-t0;printf("%s n=%d ops=%ld secs=%.1f ops/s=%.0f\n",m,n,ops,dt,ops/dt);return 0;}
