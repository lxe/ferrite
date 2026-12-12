import torch,time
x=torch.randn(4096,4096,device='cuda',dtype=torch.bfloat16)
torch.cuda.synchronize(); t=time.time()
for _ in range(50): y=x@x
torch.cuda.synchronize(); dt=time.time()-t
print("ok", torch.cuda.get_device_name(0), y.float().abs().mean().item(), "TFLOPs=%.0f"%(50*2*4096**3/dt/1e12))
c=torch.nn.Conv2d(64,64,3).cuda().half(); print("conv",c(torch.randn(8,64,128,128,device='cuda',dtype=torch.half)).shape)
print("pinned", torch.empty(1<<20).pin_memory().is_pinned())
