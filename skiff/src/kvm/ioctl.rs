//! The Linux `ioctl` request-number encoding, and one audited wrapper around
//! `libc::ioctl`.
//!
//! Every KVM operation is an `ioctl` on a file descriptor. The `request` number
//! is not arbitrary: Linux packs four fields into 32 bits so the kernel can
//! sanity-check the direction and argument size when it dispatches the call.
//! From `include/uapi/asm-generic/ioctl.h`:
//!
//! ```text
//!  bits:  31 30 | 29 ............. 16 | 15 ..... 8 | 7 ..... 0
//!         dir   |        size         |    type    |    nr
//!         (2)   |        (14)         |    (8)     |    (8)
//! ```
//!
//! We reproduce the `_IO`/`_IOR`/`_IOW`/`_IOWR` macros as `const fn`s so the
//! request numbers are computed at compile time, exactly as the C headers do.

use std::io;
use std::os::fd::RawFd;

// Field widths, straight from the kernel header.
const NRBITS: u32 = 8;
const TYPEBITS: u32 = 8;

// Where each field starts within the 32-bit request number.
const NRSHIFT: u32 = 0;
const TYPESHIFT: u32 = NRSHIFT + NRBITS; // 8
const SIZESHIFT: u32 = TYPESHIFT + TYPEBITS; // 16
const DIRSHIFT: u32 = 30; // size field is 14 bits wide: 16 + 14 = 30

// Direction, from userspace's point of view. "None" is used even for ioctls
// that pass or return a plain integer through `arg`.
const DIR_NONE: u32 = 0;
const DIR_WRITE: u32 = 1;
const DIR_READ: u32 = 2;

/// The KVM ioctl "magic" type byte (`KVMIO`). Chosen per subsystem so that
/// different drivers' ioctl numbers do not collide.
pub const KVMIO: u32 = 0xAE;

/// Assemble a raw ioctl request number from its four fields.
const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u64 {
    ((dir as u64) << DIRSHIFT)
        | ((size as u64) << SIZESHIFT)
        | ((ty as u64) << TYPESHIFT)
        | ((nr as u64) << NRSHIFT)
}

/// `_IO(type, nr)`: no argument (direction `NONE`, size `0`).
pub const fn io(ty: u32, nr: u32) -> u64 {
    ioc(DIR_NONE, ty, nr, 0)
}

/// `_IOR(type, nr, T)`: kernel writes a `T` back to userspace.
pub const fn ior<T>(ty: u32, nr: u32) -> u64 {
    ioc(DIR_READ, ty, nr, size_of::<T>() as u32)
}

/// `_IOW(type, nr, T)`: userspace passes a `T` to the kernel.
pub const fn iow<T>(ty: u32, nr: u32) -> u64 {
    ioc(DIR_WRITE, ty, nr, size_of::<T>() as u32)
}

/// `_IOWR(type, nr, T)`: a `T` travels in both directions.
pub const fn iowr<T>(ty: u32, nr: u32) -> u64 {
    ioc(DIR_READ | DIR_WRITE, ty, nr, size_of::<T>() as u32)
}

/// Issue an ioctl, translating the C `-1`/`errno` convention into `io::Result`.
///
/// On success the kernel returns a non-negative value whose meaning depends on
/// the call: the API version, a capability result, or a brand-new file
/// descriptor. We hand that value back unchanged.
///
/// # Safety
///
/// `request` must be a valid ioctl for `fd`, and `arg` must be whatever that
/// ioctl expects — a correct, live pointer, or an integer the kernel reads by
/// value. The compiler cannot check that `request` and `arg` agree; a mismatch
/// is undefined behavior. This is the one place we call `libc::ioctl`, so every
/// caller's obligation is documented here and in a `// SAFETY:` comment.
pub unsafe fn ioctl(fd: RawFd, request: u64, arg: u64) -> io::Result<libc::c_int> {
    // SAFETY: the caller promises `request` is valid for `fd` and that `arg`
    // matches what that request expects. We only read the return value.
    let ret = unsafe { libc::ioctl(fd, request as libc::c_ulong, arg as libc::c_ulong) };
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values computed by hand from the bit diagram; they must match the kernel
    // headers. See the table in lessons/02-talking-to-kvm.md.
    #[test]
    fn io_encoding_matches_the_kvm_ioctls() {
        assert_eq!(io(KVMIO, 0x00), 0xAE00); // KVM_GET_API_VERSION
        assert_eq!(io(KVMIO, 0x01), 0xAE01); // KVM_CREATE_VM
        assert_eq!(io(KVMIO, 0x03), 0xAE03); // KVM_CHECK_EXTENSION
        assert_eq!(io(KVMIO, 0x04), 0xAE04); // KVM_GET_VCPU_MMAP_SIZE
    }

    #[test]
    fn ior_sets_the_read_direction_and_size() {
        // dir READ (2 << 30) | size (4 << 16) | type 0xAE << 8 | nr 0.
        assert_eq!(ior::<u32>(KVMIO, 0x00), 0x8004_AE00);
    }

    #[test]
    fn iow_sets_the_write_bit() {
        assert_eq!(iow::<u32>(KVMIO, 0x00), 0x4004_AE00);
    }

    #[test]
    fn iowr_sets_both_direction_bits() {
        assert_eq!(iowr::<u32>(KVMIO, 0x00), 0xC004_AE00);
    }
}
