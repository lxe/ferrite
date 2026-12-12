#include <cstdio>
__global__ void k(int*p){p[threadIdx.x]=threadIdx.x*2;}
int main(){int*d;int h[32];cudaError_t e=cudaMalloc(&d,128);k<<<1,32>>>(d);cudaMemcpy(h,d,128,cudaMemcpyDeviceToHost);printf("%d %d %s\n",h[31],(int)e,cudaGetErrorString(cudaGetLastError()));cudaFree(d);return 0;}
