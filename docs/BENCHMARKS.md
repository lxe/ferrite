# Benchmarks

Microbenchmarks were measured in identical QEMU/KVM guests (`-cpu host,+invtsc`, pinned P-cores) comparing Ferrite against mainline Linux booted with `mitigations=off nokaslr audit=0 tsc=reliable nowatchdog`.

Raw logs are kept in this directory:

- [bench-ferrite.txt](bench-ferrite.txt)
- [bench-linux-tuned.txt](bench-linux-tuned.txt)
- [bench-linux-baseline.txt](bench-linux-baseline.txt)
- [netbench-raw-2026-12-03b.txt](netbench-raw-2026-12-03b.txt)

## Syscall, VM, and IPC latency

| Benchmark | Ferrite | Tuned Linux | Ratio |
|---|---:|---:|---:|
| Null syscall | 39.2 ns | 54.4 ns | 1.39x |
| `clock_gettime` (vDSO) | 15.4 ns | 15.7 ns | 1.02x |
| `pread` 4 KiB (tmpfs) | 94.5 ns | 144.6 ns | 1.53x |
| `stat` (path cache) | 140.9 ns | 209.9 ns | 1.49x |
| `open` + `close` | 254.4 ns | 341.3 ns | 1.34x |
| Page fault (anonymous) | 99.7 ns | 185.6 ns | 1.86x |
| `mmap` + `munmap` 64 KiB | 339.4 ns | 610.2 ns | 1.80x |
| Pipe roundtrip | 767.2 ns | 1,423.1 ns | 1.85x |
| `fork` + `exit` + `wait` | 8.84 us | 13.54 us | 1.53x |
| `fork` + `exec` + `wait` | 17.63 us | 27.13 us | 1.54x |

## Networking and I/O

| Benchmark | Ferrite | Tuned Linux | Notes |
|---|---:|---:|---|
| Loopback `TCP_RR` (`netperf`) | ~497k tx/s | ~313k tx/s | 1.59x |
| `virtio-net` `TCP_CRR` (`netperf`) | ~52.6k tx/s | ~43.3k tx/s | 1.21x |
| NVMe PCIe sequential read (`dd` 32 MiB) | 3.5 GB/s | — | Per-CPU SQ/CQ, 256 KiB PRP lists |
| Intel HDA `START` to first LPIB | 1.01 ms | — | 0.3 ms period jitter (`ich9-intel-hda`) |
| USB 3.0 Mass Storage (`dd` 64 MiB) | 1.1-1.2 GB/s | — | 64 KiB chained xHCI Bulk TRBs |

## Reproducing

Run the local benchmark scripts from the repository root:

```sh
./scripts/bench.sh
./scripts/bench-fair.sh
./scripts/netbench.sh
```
