// Stage 2 proof: cuInit through NVIDIA's libcuda. With no GPU it must return
// CUDA_ERROR_NO_DEVICE (100) without hanging. Build: cc -O2 cuinit.c -ldl
#include <dlfcn.h>
#include <stdio.h>
int main(void) {
    void *h = dlopen("libcuda.so.1", RTLD_NOW);
    if (!h) { printf("dlopen: %s\n", dlerror()); return 1; }
    int (*init)(unsigned) = (int (*)(unsigned))dlsym(h, "cuInit");
    int (*ver)(int *) = (int (*)(int *))dlsym(h, "cuDriverGetVersion");
    int (*name)(int, const char **) = (int (*)(int, const char **))dlsym(h, "cuGetErrorName");
    int (*count)(int *) = (int (*)(int *))dlsym(h, "cuDeviceGetCount");
    int v = 0; ver(&v);
    int r = init(0);
    const char *s = "?"; name(r, &s);
    int n = -1, rc = count(&n);
    printf("cuInit(0) = %d %s (driver API %d; cuDeviceGetCount -> %d, count %d)\n", r, s, v, rc, n);
    return 0;
}
