# Skiff design

A short, opinionated design doc. It changes as lessons land; when a decision here
and the code disagree, the code wins and this doc is wrong — fix it.

## 1. Goals and non-goals

**Goals.** Learning over completeness: build a hypervisor (VMM) by hand, on Linux
and KVM, small enough to read end to end, that can boot a tiny Linux kernel in a
micro VM and talk to it over a serial console and virtio devices. Understand both
Rust and how virtualization works underneath. A later part swaps our code for the
[rust-vmm](https://github.com/rust-vmm) crates and compares the two.

**Non-goals.**

- Not production quality, and not competing with Firecracker or Cloud Hypervisor.
- Direct kernel boot only — no BIOS/UEFI firmware, no bootloader.
- No live migration, no snapshotting, no Windows guests.
- x86_64 first; aarch64 and Apple's Hypervisor.framework are a later part, and we
  add no cross-arch abstraction traits until a second backend actually exists.

## 2. Process and thread model, and how it grows

The model starts as simple as possible and gains threads only when a lesson needs
them:

- **Lessons 3–9: single-threaded.** `main` sets up the VM, its memory and one
  vCPU, then runs that vCPU's `KVM_RUN` loop itself. Device emulation happens
  inline, on the vCPU thread, when a VM exit hands control back.
- **Lesson 10: one thread per vCPU**, plus the main thread. Shared VM state lives
  behind the usual Rust sharing primitives; shutdown and reboot have to stop all
  vCPU threads cleanly.
- **Lesson 12: a dedicated VMM thread** owns the devices and runs our own epoll
  event loop. vCPU threads no longer emulate devices inline; they kick the VMM
  thread through `ioeventfd`, and the VMM thread signals the guest back through
  `irqfd`.
- **Lesson 17: an API thread** serves a REST API over a Unix socket (Firecracker
  style) and drives configuration before boot.

## 3. Module map and boundaries

Modules arrive as lessons need them and live under `skiff/src/…`. The rule: a
module's **public API is what its tests use**. In Part VI we replace the
implementation behind that API with a rust-vmm crate and keep the same tests, so
the boundary has to be honest from the start.

| Module | Responsibility | Arrives in | Part VI replacement |
|---|---|---|---|
| `kvm` | raw ioctl numbers and `#[repr(C)]` structs; safe `Kvm`/`Vm`/`Vcpu` wrappers | L2 | `kvm-ioctls`, `kvm-bindings` |
| `memory` | `GuestMemory`: guest RAM regions, bounds-checked reads/writes by guest-physical address | L3 | `vm-memory` |
| `vcpu` | the run loop and exit dispatch | L4 | — |
| `devices` | `Bus` (PIO and MMIO address → device), device implementations | L4, L7 | `vm-device`, `vm-superio` |
| `arch::x86_64` | page tables, GDT, registers, `boot_params`, E820, MP tables | L5, L6, L8 | `linux-loader` (partly) |
| `loader` | ELF / bzImage parsing | L6 | `linux-loader` |
| `virtio` | virtio-mmio transport, split virtqueue, devices | L11+ | `virtio-queue`, `virtio-device` |
| `event` | epoll loop, eventfd | L12 | `event-manager`, `vmm-sys-util` |

Today only the seed of `kvm` exists, in `skiff/src/lib.rs`: `open_kvm` and the
`KvmUnavailable` error. Lesson 2 promotes it to a real `kvm` module.

## 4. Guest physical memory layout (x86_64)

A proposal, with numbers borrowed from Firecracker; Lesson 6 fixes the details
when the Linux boot protocol forces our hand.

| Guest-physical address | Contents |
|---|---|
| `0x0000_0000` | RAM starts. Low memory holds boot structures: GDT, page tables, `boot_params` ("zero page") at `0x7000`, kernel cmdline at `0x2_0000`. |
| `0x10_0000` (1 MiB) | kernel load address. |
| up to `min(ram_size, 3 GiB)` | RAM continues. |
| `0xC000_0000`–`0xFFFF_FFFF` | 32-bit MMIO gap: virtio-mmio devices, IOAPIC at `0xFEC0_0000`, LAPIC at `0xFEE0_0000`. |
| `4 GiB`+ | the rest of RAM, if more than 3 GiB is configured. |

Leaving the MMIO gap below 4 GiB is why RAM above ~3 GiB is pushed past the 4 GiB
mark: devices and RAM must not claim the same guest-physical addresses.

## 5. Rules we follow

- **Unsafe.** Every `unsafe` block is as small as possible and carries a
  `// SAFETY:` comment (the workspace lints enforce both: `unsafe_op_in_unsafe_fn`
  is denied, `undocumented_unsafe_blocks` warns). Raw pointers into guest memory
  never leave the `memory` module.
- **Errors.** One hand-written error enum/struct per module, with `impl Display`
  and `impl std::error::Error` (see `KvmUnavailable`) — we learn the traits rather
  than reach for `thiserror`, and we keep `anyhow` out of the library entirely.
  `main` prints the error chain.
- **Logging.** `eprintln!` for now; `log` + `env_logger` arrive in Lesson 3, when
  tracing VM exits becomes worthwhile.
- **Tests.** Pure logic gets plain unit tests. Tests that need `/dev/kvm` are
  marked `#[ignore]` and run with `cargo test -- --ignored`, so the normal suite
  (and CI) passes on a box without KVM. Guest-level tests — boot a guest, expect
  output on the serial console — arrive as integration tests from Lesson 3.
- **Arch-specific code.** x86 code lives only under `arch::x86_64`, and KVM calls
  go only through `kvm`. No abstraction traits for either until a second
  implementation exists (Part VII).
