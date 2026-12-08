//! Host tests for policy.rs (not part of the kernel build), run by
//! scripts/nvme-fence-smoke.sh: rustc --edition 2024 --test policy_tests.rs
extern crate alloc;
#[path = "policy.rs"]
#[allow(dead_code)]
mod policy;
use policy::*;

fn cmd(cdw0: u32, nsid: u32, cdw10: u32, cdw11: u32, cdw12: u32) -> Cmd { Cmd { cdw0, nsid, mptr: 0, cdw10, cdw11, cdw12 } }

#[test]
fn admin_allowlist() {
    let ok = |c: Cmd| allowed(true, &c, None);
    assert!(ok(cmd(ADM_IDENTIFY as u32, 0, 1, 0, 0)));
    assert!(ok(cmd(ADM_CREATE_IOCQ as u32, 0, 0x3f0001, 3, 0)));
    assert!(ok(cmd(ADM_CREATE_IOSQ as u32, 0, 0x3f0001, 0x10001, 0)));
    assert!(ok(cmd(ADM_SET_FEATURES as u32, 0, FID_NUM_QUEUES, 0x30003, 0)));
    assert!(ok(cmd(ADM_GET_FEATURES as u32, 0, 0x07, 0, 0)));
    for lid in 1..=3 { assert!(ok(cmd(ADM_GET_LOG_PAGE as u32, 0xffff_ffff, lid | 0x7f << 16, 0, 0))) }
    // saved features, other features, telemetry / vendor logs, LSP or RAE set
    assert!(!ok(cmd(ADM_SET_FEATURES as u32, 0, FID_NUM_QUEUES | 1 << 31, 0, 0)));
    for fid in [0x01, 0x02, 0x06, 0x0c, 0x80, 0xc0] { assert!(!ok(cmd(ADM_SET_FEATURES as u32, 0, fid, 0, 0))) }
    for lid in [0x00, 0x04, 0x07, 0x08, 0x0d, 0x80, 0xc0] { assert!(!ok(cmd(ADM_GET_LOG_PAGE as u32, 0, lid, 0, 0))) }
    assert!(!ok(cmd(ADM_GET_LOG_PAGE as u32, 0, 0x02 | 1 << 8, 0, 0)));
    assert!(!ok(cmd(ADM_GET_LOG_PAGE as u32, 0, 0x02 | 1 << 15, 0, 0)));
    // delete queues, abort, AER, namespace mgmt/attach, firmware commit/download, format, security send/recv,
    // sanitize, device self-test, virtualization, NVMe-MI, doorbell buffer, vendor-specific
    for op in [0x00, 0x04, 0x08, 0x0c, 0x0d, 0x10, 0x11, 0x14, 0x15, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e, 0x20,
               0x24, 0x7c, 0x80, 0x81, 0x82, 0x84, 0x86, 0xc0, 0xff] {
        assert!(!ok(cmd(op, 0, 0, 0, 0)), "admin opcode {op:#x}");
    }
    // fused, SGL/PSDT, metadata pointer
    assert!(!ok(cmd(ADM_IDENTIFY as u32 | 1 << 8, 0, 1, 0, 0)));
    assert!(!ok(cmd(ADM_IDENTIFY as u32 | 1 << 14, 0, 1, 0, 0)));
    assert!(!allowed(true, &Cmd { cdw0: ADM_IDENTIFY as u32, nsid: 0, mptr: 0x1000, cdw10: 1, cdw11: 0, cdw12: 0 }, None));
}

#[test]
fn io_allowlist_and_fence_edges() {
    let f = WriteFence { nsid: 1, first: 1000, last: 1999 };
    let w = |nsid: u32, slba: u64, nlb0: u32, extra: u32| allowed(false, &cmd(NVM_WRITE as u32, nsid, slba as u32, (slba >> 32) as u32, nlb0 | extra), Some(f));
    assert!(w(1, 1000, 0, 0) && w(1, 1999, 0, 0) && w(1, 1000, 999, 0));
    assert!(w(1, 1500, 0, 1 << 30) && w(1, 1500, 0, 1 << 31)); // FUA, limited retry
    assert!(!w(1, 999, 0, 0) && !w(1, 2000, 0, 0) && !w(1, 1000, 1000, 0) && !w(1, 1999, 1, 0));
    assert!(!w(2, 1500, 0, 0) && !w(0xffff_ffff, 1500, 0, 0));
    assert!(!w(1, 1500, 0, 1 << 20) && !w(1, 1500, 0, 1 << 26) && !w(1, 1500, 0, 1 << 29)); // DTYPE, PRINFO, STC
    assert!(!w(1, (1 << 32) + 1500, 0, 0)); // high LBA dword
    assert!(!allowed(false, &cmd(NVM_WRITE as u32, 1, 1500, 0, 0), None)); // no grant: no writes at all
    let e = WriteFence { nsid: 1, first: u64::MAX - 5, last: u64::MAX };
    assert!(!allowed(false, &cmd(NVM_WRITE as u32, 1, (u64::MAX - 1) as u32, (u64::MAX >> 32) as u32, 0xffff), Some(e)));
    for op in [NVM_READ, NVM_FLUSH] { assert!(allowed(false, &cmd(op as u32, 1, 0, 0, 7), None)) }
    // compare, write uncorrectable, write zeroes, DSM/TRIM, verify, reservations, copy, zone ops, vendor
    for op in [0x05, 0x04, 0x08, 0x09, 0x0c, 0x0d, 0x0e, 0x11, 0x15, 0x19, 0x79, 0x7a, 0x7d, 0x80, 0xff] {
        assert!(!allowed(false, &cmd(op, 1, 1500, 0, 0), Some(f)), "I/O opcode {op:#x}");
    }
    assert!(!allowed(false, &cmd(NVM_WRITE as u32 | 1 << 8, 1, 1500, 0, 0), Some(f)));
}

/// Random commands against a direct statement of the rule.
#[test]
fn randomized_against_reference() {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
    for _ in 0..2_000_000 {
        let first = next() % 4096;
        let f = WriteFence { nsid: 1 + (next() % 2) as u32, first, last: first + next() % 4096 };
        let (op, nsid, slba, nlb0) = (if next() % 4 == 0 { next() as u8 } else { NVM_WRITE }, 1 + (next() % 2) as u32, next() % 8192, next() % 70_000);
        let cdw12 = (nlb0 as u32 & 0xffff) | if next() % 8 == 0 { (next() as u32) & 0xffff_0000 } else { 0 };
        let c = cmd(op as u32, nsid, slba as u32, 0, cdw12);
        let n = (cdw12 & 0xffff) as u64;
        let expect = match op {
            NVM_READ | NVM_FLUSH => true,
            NVM_WRITE => cdw12 & 0x3fff_0000 == 0 && nsid == f.nsid && slba >= f.first && slba + n <= f.last,
            _ => false,
        };
        assert_eq!(allowed(false, &c, Some(f)), expect, "op {op:#x} nsid {nsid} slba {slba} cdw12 {cdw12:#x} fence {f:?}");
    }
}

#[test]
fn grants_parse() {
    let g = grants("console=tty0 nvme.rw=PARTUUID=0A1B2C3D-4E5F-4A6B-8C7D-8E9FA0B1C2D3 nvme.rw=SERIAL=S6Z2 nvme.rw=bogus");
    assert_eq!(g.partuuids, ["0a1b2c3d-4e5f-4a6b-8c7d-8e9fa0b1c2d3"]);
    assert_eq!(g.serials, ["S6Z2"]);
    assert!(grants("root=/dev/nvme0n1p5").partuuids.is_empty());
    // an empty value grants nothing (a drive with a blank serial must not match)
    let e = grants("nvme.rw=SERIAL= nvme.rw=PARTUUID=");
    assert!(e.serials.is_empty() && e.partuuids.is_empty());
}
