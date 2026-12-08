//! Bare-metal LLVM Profile-Guided Optimization (PGO) runtime (`--features pgo`).
//!
//! When built with `-Z no-profiler-runtime -C profile-generate=<dir>` and
//! `--features pgo`, LLVM instruments the kernel with branch/edge counters in
//! `__llvm_prf_data`, `__llvm_prf_cnts`, and `__llvm_prf_names`. This module
//! serializes those sections into a standard LLVM 23 raw profile (v11,
//! `InstrProfData.inc`) exposed live at `/proc/pgo` (read to capture `.profraw`,
//! write anything to reset counters).
//!
//! Zero bytes and zero overhead when built without `--features pgo`.
use alloc::vec::Vec;

#[cfg(feature = "pgo")]
mod imp {
    use alloc::vec::Vec;
    use core::ptr::{addr_of, addr_of_mut};

    // Required linker anchor for `-u __llvm_profile_runtime`
    #[used]
    #[unsafe(no_mangle)]
    pub static __llvm_profile_runtime: i32 = 0;

    // Value-profiling hooks (no-op stubs; edge/block counters drive PGO layout & inlining)
    #[unsafe(no_mangle)]
    pub extern "C" fn __llvm_profile_instrument_target(_target: u64, _data: *mut u8, _idx: u32) {}

    #[unsafe(no_mangle)]
    pub extern "C" fn __llvm_profile_instrument_memop(_target: u64, _data: *mut u8, _idx: u32) {}

    // LLVM raw profile v11 magic: 0xff 'l' 'p' 'r' 'o' 'f' 'r' 0x81
    const INSTR_PROF_RAW_MAGIC_64: u64 = (255u64 << 56)
        | ((b'l' as u64) << 48)
        | ((b'p' as u64) << 40)
        | ((b'r' as u64) << 32)
        | ((b'o' as u64) << 24)
        | ((b'f' as u64) << 16)
        | ((b'r' as u64) << 8)
        | 129u64;

    const IPVK_LAST: u64 = 2; // IndirectCallTarget=0, MemOPSize=1, VTableTarget=2
    const DATA_RECORD_BYTES: usize = 72; // LLVM 23 InstrProfData.inc (64-bit)
    // LLVM 23 IR-level PGO raw version: INSTR_PROF_RAW_VERSION (11) | VARIANT_MASK_IR_PROF (1 << 56)
    const INSTR_PROF_RAW_VERSION_IR: u64 = 11 | (1u64 << 56);

    unsafe extern "C" {
        static __llvm_prf_data_start: u8;
        static __llvm_prf_data_end: u8;
        static mut __llvm_prf_cnts_start: u8;
        static __llvm_prf_cnts_end: u8;
        static __llvm_prf_names_start: u8;
        static __llvm_prf_names_end: u8;
    }

    pub fn reset() {
        let start = addr_of_mut!(__llvm_prf_cnts_start) as usize;
        let end = addr_of!(__llvm_prf_cnts_end) as usize;
        let len = end.saturating_sub(start);
        if len > 0 {
            unsafe { core::ptr::write_bytes(start as *mut u8, 0, len); }
        }
    }

    pub fn snapshot() -> Vec<u8> {
        let data_start = addr_of!(__llvm_prf_data_start) as usize;
        let data_end = addr_of!(__llvm_prf_data_end) as usize;
        let cnts_start = addr_of!(__llvm_prf_cnts_start) as usize;
        let cnts_end = addr_of!(__llvm_prf_cnts_end) as usize;
        let names_start = addr_of!(__llvm_prf_names_start) as usize;
        let names_end = addr_of!(__llvm_prf_names_end) as usize;

        let data_bytes = data_end.saturating_sub(data_start);
        let cnts_bytes = cnts_end.saturating_sub(cnts_start);
        let names_bytes = names_end.saturating_sub(names_start);
        if data_bytes == 0 || cnts_bytes == 0 {
            return Vec::new();
        }

        let num_data = (data_bytes / DATA_RECORD_BYTES) as u64;
        let num_counters = (cnts_bytes / 8) as u64;
        let version = INSTR_PROF_RAW_VERSION_IR;
        let counters_delta = (cnts_start as u64).wrapping_sub(data_start as u64);
        let names_delta = names_start as u64;
        let pad_names = (8 - (names_bytes % 8)) % 8;

        // 19-field LLVM 23 raw profile header (InstrProfData.inc)
        let header: [u64; 19] = [
            INSTR_PROF_RAW_MAGIC_64,
            version,
            0,              // BinaryIdsSize
            num_data,       // NumData
            0,              // PaddingBytesBeforeCounters
            num_counters,   // NumCounters
            0,              // PaddingBytesAfterCounters
            0,              // NumBitmapBytes
            0,              // PaddingBytesAfterBitmapBytes
            0,              // NumUniformCounters
            0,              // PaddingBytesAfterUniformCounters
            0,              // UniformCountersDelta
            names_bytes as u64,
            counters_delta,
            0,              // BitmapDelta
            names_delta,
            0,              // NumVTables
            0,              // VNamesSize
            IPVK_LAST,      // ValueKindLast
        ];

        let total = header.len() * 8 + data_bytes + cnts_bytes + names_bytes + pad_names;
        let mut out = Vec::with_capacity(total);
        for w in header {
            out.extend_from_slice(&w.to_le_bytes());
        }
        let data_off = out.len();
        unsafe {
            out.extend_from_slice(core::slice::from_raw_parts(data_start as *const u8, data_bytes));
            out.extend_from_slice(core::slice::from_raw_parts(cnts_start as *const u8, cnts_bytes));
            out.extend_from_slice(core::slice::from_raw_parts(names_start as *const u8, names_bytes));
        }
        // Clear Values pointer & NumValueSites in each 72-byte data record since
        // bare-metal runtime captures branch/edge counters without heap value nodes.
        for i in 0..(num_data as usize) {
            let rec = data_off + i * DATA_RECORD_BYTES;
            out[rec + 48..rec + 56].fill(0);
            out[rec + 60..rec + 66].fill(0);
        }
        for _ in 0..pad_names {
            out.push(0);
        }
        out
    }
}

pub fn reset() {
    #[cfg(feature = "pgo")]
    imp::reset();
}

pub fn snapshot() -> Vec<u8> {
    #[cfg(feature = "pgo")]
    { return imp::snapshot(); }
    #[cfg(not(feature = "pgo"))]
    Vec::new()
}
