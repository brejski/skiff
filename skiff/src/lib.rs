//! Skiff — a small KVM-based hypervisor for micro VMs.
//!
//! This is the library crate; the `skiff` binary (`src/main.rs`) is a thin
//! wrapper over it. The split lets integration tests in `skiff/tests/` — and,
//! in Part VI, tests that compare our code with rust-vmm — drive the real API,
//! which they can only do for a library crate, not a binary.
//!
//! KVM is the part of the Linux kernel that drives the CPU's virtualization
//! extensions (Intel VT-x / AMD-V). Userspace reaches it through ioctls on
//! file descriptors that descend from opening `/dev/kvm`. The [`kvm`] module
//! holds everything KVM-specific, kept in one place so Part VI can swap it for
//! the rust-vmm crates behind the same tests.

pub mod kvm;
