//! Linux x86-64 UAPI constants and ABI definitions with specification citations.
//!
//! Centralizes POSIX / Linux ABI constants (`<uapi/linux/*.h>`, `<uapi/asm-generic/*.h>`)
//! so upper-kernel syscall and VFS code never relies on unexplained magic literals.
#![deny(unsafe_code)]

pub mod fs;
pub mod ioctl;
pub mod mm;
