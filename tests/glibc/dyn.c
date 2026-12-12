// glibc dynamic binary: TLS, pthreads, dlopen, stdio, malloc arenas.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <dlfcn.h>
#include <math.h>
#include <unistd.h>
#include <sys/mman.h>
#include <stdatomic.h>
static __thread int tls = 5;
static atomic_long total;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int ready;
static void *worker(void *arg) {
    long id = (long)arg;
    tls += (int)id;
    void *p = malloc(1000 + id * 100);
    memset(p, (int)id, 1000);
    long s = 0;
    for (int i = 0; i < 100000; i++) s += i % (id + 2);
    atomic_fetch_add(&total, s);
    pthread_mutex_lock(&mu);
    ready++;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
    free(p);
    return (void *)(long)tls;
}
int main(void) {
    printf("main tls=%d\n", tls);
    pthread_t t[8];
    for (long i = 0; i < 8; i++) pthread_create(&t[i], 0, worker, (void *)i);
    pthread_mutex_lock(&mu);
    while (ready < 8) pthread_cond_wait(&cv, &mu);
    pthread_mutex_unlock(&mu);
    long sum = 0;
    for (int i = 0; i < 8; i++) { void *r; pthread_join(t[i], &r); sum += (long)r; }
    printf("threads tls sum=%ld total=%ld main tls=%d\n", sum, (long)total, tls);
    void *h = dlopen("libm.so.6", RTLD_NOW);
    double (*c)(double) = h ? (double (*)(double))dlsym(h, "cos") : 0;
    printf("dlopen libm %s cos(0)=%.1f\n", h ? "ok" : dlerror(), c ? c(0.0) : -1.0);
    char *big = malloc(64 << 20); memset(big, 1, 64 << 20); printf("big malloc ok %d\n", big[12345]); free(big);
    printf("pid>0 %d, pagesize %ld\n", getpid() > 0, sysconf(_SC_PAGESIZE));
    return 0;
}
