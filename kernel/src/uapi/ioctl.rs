//! Linux x86-64 generic `ioctl(2)` request numbers (`<uapi/asm-generic/ioctls.h>`).
#![allow(dead_code)]

/// Acquire controlling terminal (`TIOCSCTTY`).
pub const TIOCSCTTY: u32 = 0x540E;
/// Bytes available to read (`FIONREAD` / `TIOCINQ`).
pub const FIONREAD: u32 = 0x541B;
/// Set/clear non-blocking I/O (`FIONBIO`).
pub const FIONBIO: u32 = 0x5421;
/// Clear close-on-exec flag (`FIONCLEX`).
pub const FIONCLEX: u32 = 0x5450;
/// Set close-on-exec flag (`FIOCLEX`).
pub const FIOCLEX: u32 = 0x5451;
