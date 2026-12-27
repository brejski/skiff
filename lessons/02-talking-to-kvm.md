# Lesson 2 — Talking to KVM

## Goal

Lesson 0 proved we can *open* `/dev/kvm`. This lesson makes the first real
conversation with the kernel's virtualization layer. By the end we have:

- a hand-written `ioctl` layer: the Linux ioctl-number encoding as `const fn`s,
  and one small `unsafe` wrapper around `libc::ioctl`,
- a `Kvm` handle (the open device) that can:
  - read the KVM API version and check it is `12`,
  - query capabilities with `KVM_CHECK_EXTENSION`,
  - report the vCPU `mmap` size (we'll need it in Lesson 3),
  - **create a VM**, handing back a `Vm` that owns the VM file descriptor,
- unit tests for the ioctl-number encoding (no hardware needed) and an
  `#[ignore]`d integration test that talks to real KVM.

No guest memory and no vCPU yet — that's Lesson 3. This lesson is about the
plumbing: how a Rust program issues ioctls safely, and the first three or four
KVM ioctls every VMM starts with.

This is our first use of `libc` and our first `unsafe`. We take both slowly.

## Background

### KVM's three-level fd hierarchy

KVM hands out file descriptors in three nested layers, each created by an ioctl
on the layer above it:

```
/dev/kvm  ── KVM_CREATE_VM ─▶  VM fd  ── KVM_CREATE_VCPU ─▶  vCPU fd
(system)                       (one VM)                      (one vCPU)
```

- **System fd** — from opening `/dev/kvm`. Global queries (`KVM_GET_API_VERSION`,
  `KVM_CHECK_EXTENSION`, `KVM_GET_VCPU_MMAP_SIZE`) and `KVM_CREATE_VM`.
- **VM fd** — one per virtual machine. Memory regions, the in-kernel irqchip,
  creating vCPUs.
- **vCPU fd** — one per virtual CPU. Registers and the run loop.

This lesson reaches the first two levels. Modeling them as distinct Rust types
(`Kvm`, `Vm`, and later `Vcpu`) keeps the ioctls that are only valid on one
level from being callable on another — the type system enforces the hierarchy.

### What an ioctl *is*

`ioctl(fd, request, arg)` is the kernel's catch-all "do a device-specific
operation" syscall. `request` is a number identifying the operation; `arg` is
usually a pointer to a struct, or sometimes a plain integer, and its meaning
depends entirely on `request`. KVM is almost entirely an ioctl-driven API.

### The ioctl-number encoding (`_IO`/`_IOR`/`_IOW`/`_IOWR`)

The `request` number is not arbitrary — Linux packs four fields into a 32-bit
value so the kernel can sanity-check calls (direction and argument size) at
dispatch time. From `include/uapi/asm-generic/ioctl.h`:

```
 bits:  31 30 | 29 ................ 16 | 15 ....... 8 | 7 ....... 0
        dir   |        size            |    type      |     nr
        (2)   |        (14)            |    (8)       |     (8)
```

- **nr** — the command number within the driver (0, 1, 3, …).
- **type** — an 8-bit "magic" number per subsystem, chosen so different drivers'
  ioctls don't collide. KVM's is `KVMIO = 0xAE`.
- **size** — `sizeof` the argument struct (0 when the arg is just an int).
- **dir** — `_IOC_NONE = 0`, `_IOC_WRITE = 1`, `_IOC_READ = 2` (read/write is
  from *userspace's* point of view; both bits set = `_IOWR`). "None" is used
  even for ioctls that pass or return a plain integer via `arg`.

The C macros map to:

- `_IO(type, nr)`            → dir `NONE`, size `0`
- `_IOR(type, nr, datatype)` → dir `READ`,  size `sizeof(datatype)`
- `_IOW(type, nr, datatype)` → dir `WRITE`
- `_IOWR(type, nr, datatype)`→ dir `READ|WRITE`

We reproduce these as `const fn`s in Rust. The KVM ioctls in this lesson are all
`_IO` (the arg/return is a plain `int`), but we build the full set now because
Lesson 3 onward needs `_IOW`/`_IOR` for struct arguments.

**Test vectors** (compute these by hand from the diagram and hard-code them in a
test; they must match the kernel headers):

| ioctl | macro | value |
|---|---|---|
| `KVM_GET_API_VERSION`   | `_IO(0xAE, 0x00)` | `0xAE00` |
| `KVM_CREATE_VM`         | `_IO(0xAE, 0x01)` | `0xAE01` |
| `KVM_CHECK_EXTENSION`   | `_IO(0xAE, 0x03)` | `0xAE03` |
| `KVM_GET_VCPU_MMAP_SIZE`| `_IO(0xAE, 0x04)` | `0xAE04` |
| *synthetic:* `_IOR::<u32>(0xAE, 0x00)` | — | `0x8004_AE00` |

The last row exercises the `dir` and `size` fields that the `_IO` rows leave at
zero: `dir = READ (2) << 30 = 0x8000_0000`, `size = 4 << 16 = 0x0004_0000`.

### FFI, `libc`, and our first `unsafe`

`libc` is a thin Rust crate exposing the C standard library and syscall wrappers
with their real signatures. `libc::ioctl` is declared roughly as:

```rust
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
```

- `extern "C"` — use the C calling convention (how args are passed in
  registers/stack). Required to call into a C ABI function.
- variadic (`...`) — the third arg is untyped at the C level; we pass our `arg`
  (an integer, or a pointer cast to an integer) and the kernel interprets it per
  `request`.
- `unsafe` — the compiler cannot verify that `request` matches what `arg` points
  to, or that `fd` is valid. Getting it wrong is undefined behavior. **This is
  exactly why we wrap it:** one audited `unsafe` wrapper, documented with a
  `// SAFETY:` comment (our workspace lints require one), instead of scattering
  raw calls.

Return convention: `ioctl` returns `-1` on error and sets `errno`; otherwise a
non-negative value whose meaning depends on the call (the API version, a
capability result, or a new fd). Our wrapper turns `-1` into
`io::Error::last_os_error()` and passes any non-negative value back.

### Owning file descriptors: `OwnedFd`

Lesson 0 stored the device as a `std::fs::File`, which closes on drop. For the
VM we get a *raw* descriptor back as the return value of an ioctl. The idiomatic
owner for a bare descriptor is `std::os::fd::OwnedFd`: it closes on drop just
like `File`, and both give us `.as_raw_fd()` to pass to `libc::ioctl`. Wrapping
the returned fd in `OwnedFd` is one tiny `unsafe` (we promise the fd is valid and
freshly owned); after that, cleanup is automatic — no `close()` to forget.

## Design & signatures

New module `skiff/src/kvm/`, so KVM-specific code stays in one place (CLAUDE.md:
keep the KVM layer swappable for Part VI). `main.rs` shrinks to a thin driver.

```
skiff/src/
├── main.rs            # open KVM, print version + a few caps, create a VM
└── kvm/
    ├── mod.rs         # Kvm, Vm, Error, capability constants
    └── ioctl.rs       # ioctl-number const fns + the unsafe ioctl wrapper
```

### `kvm/ioctl.rs`

```rust
use std::io;
use std::os::fd::RawFd;

// Field widths and the KVM magic, straight from the kernel header.
const NRBITS:   u32 = 8;
const TYPEBITS: u32 = 8;
const SIZEBITS: u32 = 14;
const NRSHIFT:   u32 = 0;
const TYPESHIFT: u32 = NRSHIFT + NRBITS;        // 8
const SIZESHIFT: u32 = TYPESHIFT + TYPEBITS;    // 16
const DIRSHIFT:  u32 = SIZESHIFT + SIZEBITS;    // 30
const DIR_NONE: u32 = 0;
const DIR_WRITE: u32 = 1;
const DIR_READ:  u32 = 2;

/// The KVM ioctl "magic" type byte (`KVMIO`).
pub const KVMIO: u32 = 0xAE;

/// Assemble a raw ioctl request number.
const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u64 { /* shifts + OR */ }

pub const fn io(ty: u32, nr: u32) -> u64 { /* dir NONE, size 0 */ }
pub const fn ior<T>(ty: u32, nr: u32) -> u64 { /* dir READ,  size = size_of::<T>() */ }
pub const fn iow<T>(ty: u32, nr: u32) -> u64 { /* dir WRITE */ }
pub const fn iowr<T>(ty: u32, nr: u32) -> u64 { /* dir READ|WRITE */ }

/// Issue an ioctl and translate the `-1`/errno convention into `io::Result`.
///
/// # Safety
/// `request` must be a valid KVM ioctl for `fd`, and `arg` must satisfy whatever
/// that ioctl expects (a correct pointer, or an integer it reads by value).
pub unsafe fn ioctl(fd: RawFd, request: u64, arg: u64) -> io::Result<libc::c_int>;
```

Notes for the student:
- `size_of::<T>()` is usable in a `const fn`; cast to `u32`.
- `libc::ioctl`'s `request` parameter is `c_ulong`; cast when calling.
- Keep the magic numbers as named `const`s with the header comment — don't
  inline `0xAE` at call sites.

### `kvm/mod.rs`

```rust
/// Current KVM ABI version. KVM_GET_API_VERSION must return exactly this.
pub const KVM_API_VERSION: i32 = 12;

// Capability ids for KVM_CHECK_EXTENSION (from uapi/linux/kvm.h).
pub const KVM_CAP_USER_MEMORY: u32 = 3;     // userspace-backed guest RAM (Lesson 3)
pub const KVM_CAP_NR_VCPUS: u32 = 9;        // recommended max vCPUs
pub const KVM_CAP_NR_MEMSLOTS: u32 = 10;

#[derive(Debug)]
pub enum Error {
    OpenDevice(io::Error),                        // keeps Lesson 0's hint()
    Ioctl { name: &'static str, source: io::Error },
    UnsupportedApiVersion(i32),                   // got != KVM_API_VERSION
}

/// The open `/dev/kvm` device — the KVM "system" handle.
pub struct Kvm { fd: OwnedFd }

impl Kvm {
    pub fn new() -> Result<Self, Error>;                 // open /dev/kvm RW
    pub fn api_version(&self) -> Result<i32, Error>;     // + verify == 12
    pub fn check_extension(&self, cap: u32) -> Result<i32, Error>;
    pub fn vcpu_mmap_size(&self) -> Result<usize, Error>;
    pub fn create_vm(&self) -> Result<Vm, Error>;        // wraps returned fd in Vm
}

/// A single virtual machine (the VM-level fd).
pub struct Vm { fd: OwnedFd }
impl Vm {
    // Methods arrive in Lesson 3 (memory) and 4 (vCPUs). For now it just owns
    // the fd; add `as_raw_fd()`/an accessor if main wants to print it.
}
```

Design points:
- `api_version()` both reads and validates: it returns `UnsupportedApiVersion`
  if the kernel reports anything but `12`. (`create_vm` on a `_IO` ioctl with
  `arg = 0` gives a plain VM; the `arg` selects machine type on some arches, 0 =
  default.)
- `Error` absorbs Lesson 0's `KvmUnavailable`. Move the `hint()` logic onto the
  `OpenDevice` variant and keep the existing tests (retargeted at the new type).
- Every ioctl call goes through the `kvm::ioctl::ioctl` wrapper inside a
  documented `unsafe` block; map `-1`/errno into `Error::Ioctl { name, source }`
  with a static `name` so messages say which ioctl failed.

### `main.rs`

Thin driver: `Kvm::new()?`, print the API version, print whether
`KVM_CAP_USER_MEMORY` is supported and the recommended vCPU count, print the
vCPU mmap size, then `create_vm()?` and report success. On error, print the
message and (for `OpenDevice`) the hint, and return `ExitCode::FAILURE` — same
shape as Lesson 0.

### `Cargo.toml`

First dependency. Allowed by CLAUDE.md (`libc` is explicitly permitted in
Parts I–V):

```toml
[dependencies]
libc = "0.2"
```

## Rust concepts in this lesson

- FFI basics: `extern "C"`, the `libc` crate, variadic C functions, `c_int`/
  `c_ulong`.
- `unsafe`: why `ioctl` is unsafe, how a thin audited wrapper + `// SAFETY:`
  comment contains it (workspace lints *require* the comment).
- `const fn` and `size_of::<T>()` at compile time; bit manipulation.
- Raw vs owned descriptors: `RawFd`, `AsRawFd`, `OwnedFd`, `FromRawFd`, and why
  `OwnedFd::from_raw_fd` is `unsafe`.
- Modules: splitting code into `kvm/mod.rs` + `kvm/ioctl.rs`, `pub` visibility.
- Enum error types with `Display`, `std::error::Error`, and `source()`.

## How to test

Unit tests (no hardware — run everywhere, including CI):

- Encoding matches the table above: `io(KVMIO, 0) == 0xAE00`, `0x01 → 0xAE01`,
  `0x03 → 0xAE03`, `0x04 → 0xAE04`, and `ior::<u32>(KVMIO, 0) == 0x8004_AE00`.
- `iow::<u32>` sets the write bit (`0x4004_AE00`); `iowr::<u32>` sets both.
- The Lesson 0 error→hint tests, retargeted onto `Error::OpenDevice`.

Integration test (needs `/dev/kvm`; mark `#[ignore]`, run with
`cargo test -- --ignored`):

- `Kvm::new()` succeeds, `api_version() == 12`,
  `check_extension(KVM_CAP_USER_MEMORY) > 0`, `vcpu_mmap_size() >= 4096` (a page),
  and `create_vm()` returns `Ok`.

| Check | Command | Expected |
|---|---|---|
| Builds, lints, unit tests | `cargo clippy --all-targets -- -D warnings && cargo test` | clean, all pass |
| Talks to real KVM | `cargo test -- --ignored` | integration test passes |
| End to end | `cargo run` | prints API version 12, `KVM_CAP_USER_MEMORY: yes`, mmap size, `VM created` |
| No KVM path | `sudo rmmod kvm_intel && cargo run` | Lesson 0-style hint, non-zero exit (then `sudo modprobe kvm_intel`) |

(GitHub's Linux runners do expose `/dev/kvm`, so we *could* drop `--ignored` in
CI later; keep it ignored for now to keep CI hardware-independent.)

## Student review checklist

- [ ] Re-derive the four `_IO` values and the `_IOR::<u32>` value from the bit
      diagram by hand; confirm the tests encode the same numbers.
- [ ] Read the `unsafe fn ioctl` wrapper. Explain what each part of its
      `// SAFETY:` comment is promising, and what would be UB without it.
- [ ] Explain why `KVM_GET_API_VERSION` uses direction `_IOC_NONE` even though
      it returns a value.
- [ ] Follow a raw fd from `create_vm`'s ioctl return into `OwnedFd`; explain who
      closes it and when, and why `from_raw_fd` is `unsafe`.
- [ ] Explain why `Kvm` and `Vm` are separate types rather than one struct with
      all the methods.
- [ ] `cargo test` (unit) and `cargo test -- --ignored` (hardware) both green.
