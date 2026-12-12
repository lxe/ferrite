#include <cstdio>
#include <chrono>
__global__ void e(){}
using C=std::chrono::steady_clock; double us(C::time_point a){return std::chrono::duration<double,std::micro>(C::now()-a).count();}
int main(){ cudaFree(0); e<<<1,1>>>(); cudaDeviceSynchronize();
 auto t=C::now(); for(int i=0;i<10000;i++) e<<<1,1>>>(); cudaDeviceSynchronize(); printf("launch %.2f us\n",us(t)/10000);
 t=C::now(); for(int i=0;i<1000;i++){e<<<1,1>>>(); cudaDeviceSynchronize();} printf("launch+sync %.2f us\n",us(t)/1000);
 void*p; t=C::now(); for(int i=0;i<200;i++){cudaMalloc(&p,64<<20); cudaFree(p);} printf("malloc/free 64MB %.1f us\n",us(t)/200);
 size_t n=1<<30; void*d; cudaMalloc(&d,n); void*h; cudaMallocHost(&h,n); cudaMemcpy(d,h,n,cudaMemcpyHostToDevice);
 t=C::now(); for(int i=0;i<5;i++) cudaMemcpy(d,h,n,cudaMemcpyHostToDevice); printf("H2D pinned %.1f GB/s\n",5.0*n/us(t)/1e3);
 t=C::now(); for(int i=0;i<5;i++) cudaMemcpy(h,d,n,cudaMemcpyDeviceToHost); printf("D2H pinned %.1f GB/s\n",5.0*n/us(t)/1e3);
 void*d2; cudaMalloc(&d2,n); t=C::now(); for(int i=0;i<20;i++) cudaMemcpy(d2,d,n,cudaMemcpyDeviceToDevice); cudaDeviceSynchronize(); printf("D2D %.0f GB/s\n",20.0*2*n/us(t)/1e3);
 return 0;}
