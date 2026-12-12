#include <cstdio>
__global__ void k(float*a,float*b,int n){int i=blockIdx.x*blockDim.x+threadIdx.x; if(i<n) b[i]=a[i]*2.f+1.f;}
int main(){const int n=1<<24; float*h=(float*)malloc(n*4); for(int i=0;i<n;i++)h[i]=i%1000;
float *a,*b; cudaError_t e1=cudaMalloc(&a,n*4), e2=cudaMalloc(&b,n*4);
cudaMemcpy(a,h,n*4,cudaMemcpyHostToDevice); k<<<(n+255)/256,256>>>(a,b,n); cudaMemcpy(h,b,n*4,cudaMemcpyDeviceToHost);
printf("malloc %d %d last=%s h[999]=%f\n",e1,e2,cudaGetErrorString(cudaGetLastError()),h[999]);
float*m; cudaError_t e3=cudaMallocManaged(&m,1024); printf("managed %d %s\n",e3,cudaGetErrorString(e3));
float*p; cudaError_t e4=cudaMallocHost(&p,1<<20); printf("pinned %d\n",e4);
int v; cudaDeviceGetAttribute(&v,cudaDevAttrManagedMemory,0); printf("attr managed=%d\n",v); return 0;}
