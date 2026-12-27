//! The KVM layer: safe wrappers over the raw ioctl interface.
//!
//! KVM hands out file descriptors in three nested levels, each created by an
//! ioctl on the level above:
//!
//! ```text
//! /dev/kvm ── KVM_CREATE_VM ─▶ VM fd ── KVM_CREATE_VCPU ─▶ vCPU fd
//! (system)                     (one VM)                    (one vCPU)
//! ```
//!
//! This lesson reaches the first two levels, modelled as distinct types
//! ([`Kvm`] and [`Vm`]). Making them separate types means an ioctl that is only
//! valid on the VM fd cannot be called on the system fd: the hierarchy is
//! enforced by the type system, not by convention. The vCPU level arrives in
//! Lesson 3/4.

// Public so the encoding helpers (`io`, `ior`, `iow`, `iowr`) are part of the
// KVM layer's API: Lesson 3 onward needs `_IOW`/`_IOR` for struct-argument
// ioctls, and exposing them now keeps them reachable (not dead code) and
// testable from `tests/`.
pub mod ioctl;

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use ioctl::{KVMIO, io};

/// The KVM character device.
pub const KVM_DEVICE: &str = "/dev/kvm";

/// The KVM ABI version. `KVM_GET_API_VERSION` has returned exactly this since
/// Linux 2.6.22; anything else means an ABI we do not understand.
pub const KVM_API_VERSION: i32 = 12;

// Capability ids for `KVM_CHECK_EXTENSION`, from uapi/linux/kvm.h.
/// Userspace-backed guest RAM (`KVM_SET_USER_MEMORY_REGION`), needed in Lesson 3.
pub const KVM_CAP_USER_MEMORY: u32 = 3;
/// Recommended maximum number of vCPUs for a VM.
pub const KVM_CAP_NR_VCPUS: u32 = 9;
/// Maximum number of memory slots.
pub const KVM_CAP_NR_MEMSLOTS: u32 = 10;

// Request numbers for the ioctls this lesson uses. All are `_IO`: the argument
// (or return) is a plain integer, so direction is NONE and size is 0.
const KVM_GET_API_VERSION: u64 = io(KVMIO, 0x00);
const KVM_CREATE_VM: u64 = io(KVMIO, 0x01);
const KVM_CHECK_EXTENSION: u64 = io(KVMIO, 0x03);
const KVM_GET_VCPU_MMAP_SIZE: u64 = io(KVMIO, 0x04);

/// Anything that can go wrong talking to KVM in this lesson.
///
/// One error enum for the module (CLAUDE.md rule). It absorbs Lesson 0's
/// `KvmUnavailable`: opening the device is now the [`Error::OpenDevice`]
/// variant, and its [`Error::hint`] still points at the usual WSL2 causes.
#[derive(Debug)]
pub enum Error {
    /// `/dev/kvm` could not be opened.
    OpenDevice(io::Error),
    /// An ioctl failed; `name` says which one, for a readable message.
    Ioctl {
        name: &'static str,
        source: io::Error,
    },
    /// The kernel reported an API version other than [`KVM_API_VERSION`].
    UnsupportedApiVersion(i32),
}

impl Error {
    /// A human-sized suggestion for the most likely cause, when we have one.
    ///
    /// Only [`Error::OpenDevice`] carries a hint: the three interesting cases on
    /// a WSL2 dev box are the module not being loaded (`NotFound`), the device
    /// not being openable by this user (`PermissionDenied`), and everything else.
    pub fn hint(&self) -> Option<&'static str> {
        let Error::OpenDevice(source) = self else {
            return None;
        };
        Some(match source.kind() {
            ErrorKind::NotFound => {
                "the KVM module does not seem to be loaded. Try `sudo modprobe kvm_intel`. \
                 If that fails, nested virtualization is probably off: set \
                 `nestedVirtualization=true` under `[wsl2]` in C:\\Users\\<you>\\.wslconfig, \
                 then run `wsl --shutdown` in PowerShell."
            }
            ErrorKind::PermissionDenied => {
                "the device exists but this user cannot open it. Make it group-readable \
                 (`sudo chgrp kvm /dev/kvm && sudo chmod 660 /dev/kvm`) and join that group \
                 (`sudo usermod -aG kvm $USER`), then restart WSL so the membership applies."
            }
            _ => "this error is not one we have a specific hint for yet.",
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::OpenDevice(source) => write!(f, "cannot open {KVM_DEVICE}: {source}"),
            Error::Ioctl { name, source } => write!(f, "ioctl {name} failed: {source}"),
            Error::UnsupportedApiVersion(got) => write!(
                f,
                "unsupported KVM API version {got} (expected {KVM_API_VERSION})"
            ),
        }
    }
}

impl std::error::Error for Error {
    /// Lets callers walk the chain down to the underlying I/O error.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::OpenDevice(source) | Error::Ioctl { source, .. } => Some(source),
            Error::UnsupportedApiVersion(_) => None,
        }
    }
}

/// The open `/dev/kvm` device — the KVM "system" handle.
///
/// Owns the device fd through [`OwnedFd`], so it is closed on drop.
pub struct Kvm {
    fd: OwnedFd,
}

impl Kvm {
    /// Open `/dev/kvm` read-write. Read-write because later lessons issue ioctls
    /// that mutate kernel state and `mmap` the shared `kvm_run` page.
    pub fn new() -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(KVM_DEVICE)
            .map_err(Error::OpenDevice)?;
        // `File` converts to `OwnedFd` without unsafe: it already owns a valid fd.
        Ok(Kvm { fd: file.into() })
    }

    /// Read the KVM API version and verify it is [`KVM_API_VERSION`].
    pub fn api_version(&self) -> Result<i32, Error> {
        // SAFETY: KVM_GET_API_VERSION is a valid system-fd ioctl that takes no
        // argument; the kernel ignores `arg`, so passing 0 is sound.
        let version = unsafe { ioctl::ioctl(self.fd.as_raw_fd(), KVM_GET_API_VERSION, 0) }
            .map_err(|source| Error::Ioctl {
                name: "KVM_GET_API_VERSION",
                source,
            })?;
        if version == KVM_API_VERSION {
            Ok(version)
        } else {
            Err(Error::UnsupportedApiVersion(version))
        }
    }

    /// Query a capability with `KVM_CHECK_EXTENSION`. Returns 0 if unsupported,
    /// otherwise a positive value whose meaning depends on the capability.
    pub fn check_extension(&self, cap: u32) -> Result<i32, Error> {
        // SAFETY: KVM_CHECK_EXTENSION reads the capability id passed by value in
        // `arg`; no pointer is involved.
        unsafe { ioctl::ioctl(self.fd.as_raw_fd(), KVM_CHECK_EXTENSION, cap as u64) }.map_err(
            |source| Error::Ioctl {
                name: "KVM_CHECK_EXTENSION",
                source,
            },
        )
    }

    /// The size, in bytes, of the per-vCPU `kvm_run` region we must `mmap` in
    /// Lesson 3. Returned as the ioctl's value, not via a pointer.
    pub fn vcpu_mmap_size(&self) -> Result<usize, Error> {
        // SAFETY: KVM_GET_VCPU_MMAP_SIZE takes no argument; `arg` is ignored.
        let size = unsafe { ioctl::ioctl(self.fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0) }
            .map_err(|source| Error::Ioctl {
                name: "KVM_GET_VCPU_MMAP_SIZE",
                source,
            })?;
        Ok(size as usize)
    }

    /// Create a virtual machine, returning a [`Vm`] that owns its fd.
    pub fn create_vm(&self) -> Result<Vm, Error> {
        // SAFETY: KVM_CREATE_VM takes a machine-type integer in `arg`; 0 selects
        // the default type on x86_64. On success it returns a fresh VM fd.
        let raw =
            unsafe { ioctl::ioctl(self.fd.as_raw_fd(), KVM_CREATE_VM, 0) }.map_err(|source| {
                Error::Ioctl {
                    name: "KVM_CREATE_VM",
                    source,
                }
            })?;
        // SAFETY: on success the ioctl returned a brand-new, valid file
        // descriptor that nothing else owns, so taking ownership of it is sound.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Vm { fd })
    }
}

/// A single virtual machine (the VM-level fd).
///
/// For now it only owns the fd; memory regions (Lesson 3) and vCPUs (Lesson 4)
/// add methods here.
pub struct Vm {
    fd: OwnedFd,
}

impl Vm {
    /// The raw VM file descriptor, for logging and for the ioctls later lessons
    /// will issue against it.
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_device_suggests_loading_the_module() {
        let err = Error::OpenDevice(io::Error::from(ErrorKind::NotFound));
        let hint = err.hint().expect("OpenDevice has a hint");
        assert!(hint.contains("modprobe kvm_intel"), "got: {hint}");
    }

    #[test]
    fn permission_denied_suggests_the_kvm_group() {
        let err = Error::OpenDevice(io::Error::from(ErrorKind::PermissionDenied));
        let hint = err.hint().expect("OpenDevice has a hint");
        assert!(hint.contains("usermod -aG kvm"), "got: {hint}");
    }

    #[test]
    fn non_open_errors_have_no_hint() {
        assert!(Error::UnsupportedApiVersion(11).hint().is_none());
    }

    #[test]
    fn display_mentions_the_device_path() {
        let shown = Error::OpenDevice(io::Error::from(ErrorKind::NotFound)).to_string();
        assert!(shown.contains(KVM_DEVICE), "got: {shown}");
    }
}
