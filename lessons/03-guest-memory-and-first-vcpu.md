# Lesson 3 — Guest memory & first vCPU

## Goal

Lesson 2 created a VM, but an empty one: no RAM, no CPU, nothing to run. This
lesson makes the guest *execute* for the first time. By the end we:

- allocate host memory with `mmap` and wrap it in a safe `GuestMemory` type,
- hand that memory to the VM as a **memory slot** with
  `KVM_SET_USER_MEMORY_REGION` (our first struct-argument ioctl),
- create a **vCPU** (the third and last fd level) and `mmap` its shared
  `kvm_run` communication page,
- load ~7 bytes of hand-assembled 16-bit real-mode code into guest RAM, point
  the vCPU at it, and run it,
- handle the two VM exits it produces — a port write (`KVM_EXIT_IO`) and a halt
  (`KVM_EXIT_HLT`) — printing the byte the guest sends to serial port `0x3f8`.

This is the heart of what a hypervisor *is*: a loop that enters guest mode, and
services the guest when it traps back out. Everything after this lesson is more
memory, more registers, and more exit kinds.

This lesson is explanation-heavy on purpose — the mechanisms here (two address
spaces, memory slots, the run loop, VM exits) are the foundation for every later
lesson, so we spend the words now.

---

## Background

### 1. Two address spaces, and the map between them

A guest thinks it has physical memory starting at address 0. It does not. What
it has is **guest-physical** addresses (GPAs) that the hardware translates, a
second time, into **host-physical** addresses behind the guest's back. Our job
as the VMM is to supply the backing: we allocate ordinary host memory and tell
KVM "guest-physical range `[X, X+size)` is backed by *this* host pointer."

Three address spaces are in play:

- **Guest-virtual** — what code inside the guest uses once it sets up paging.
  In real mode (where we start) there is no guest paging, so this equals…
- **Guest-physical (GPA)** — the guest's idea of RAM. This is what our memory
  slots describe.
- **Host-virtual (HVA)** — a pointer in *our* process, the return value of
  `mmap`. This is what we give KVM as `userspace_addr`.

Walk a single guest memory access all the way through:

```
guest executes a load from GPA 0x1000
      │
      ▼  (hardware second-level translation, set up from our memory slot)
KVM finds the slot covering 0x1000: GPA base 0, HVA = mmap pointer P
      │
      ▼
host-virtual address = P + (0x1000 - 0) = P + 0x1000
      │
      ▼  (normal host paging)
host-physical page → the actual byte
```

The CPU does the GPA→HPA step in hardware (Intel calls the tables **EPT**,
Extended Page Tables; AMD calls them NPT). We never build those tables by hand —
we just register slots, and KVM programs the hardware. When the guest touches a
GPA that **no slot covers**, the hardware cannot translate it and exits to us
(an MMIO exit, Lesson 4); that is exactly the self-check question from Lesson 1.

### 2. Why `mmap`, not a `Vec<u8>`

We need a chunk of host memory with three properties:

- **page-aligned** — KVM registers memory in page units; the host address must
  sit on a 4 KiB boundary.
- **a stable address** — the kernel stores the `userspace_addr` and keeps using
  it; it must not move. A `Vec` can reallocate and move on growth.
- **handed to the kernel by raw address** — we pass a bare pointer across the
  FFI boundary.

`mmap(MAP_ANONYMOUS | MAP_PRIVATE)` gives us exactly this: a fresh, page-aligned,
zero-filled region at a fixed address that lives until we `munmap` it. It is our
next use of `unsafe` and of RAII: `GuestMemory` owns the mapping and calls
`munmap` in `Drop`, so there is no leak and no manual cleanup to forget.

#### Do we consume all the RAM up front? No — it is demand-paged

Mapping, say, 1 MiB (or gigabytes) does **not** immediately take that much host
physical memory. `mmap` only reserves a *range of virtual addresses*; the kernel
backs each page with real physical memory lazily, on the **first access**, from
a shared zero page (copy-on-write on the first write). So host RSS grows only as
pages are actually touched — exactly the lazy behaviour the question asks for,
and we get it for free from anonymous `mmap` (one more reason over a `Vec`,
which some operations eagerly write through).

This composes with KVM's second-level translation into true lazy guest RAM:
when the guest first writes a GPA, the hardware faults because no host page
backs that HVA yet; KVM resolves it by faulting the HVA in our mapping, which
triggers the host's ordinary demand paging and allocates one physical page *then*.
Guest memory commitment therefore tracks host allocation page by page.

#### Overcommit: promising more guest RAM than the host has

Because a page costs the host nothing until it is touched, we can configure a VM
with **more guest RAM than the host physically owns**, and run several such VMs
at once whose configured totals far exceed host RAM. This is **memory
overcommit**, and it is the same trick the Linux kernel already plays on ordinary
processes: `malloc`/`mmap` hand out address space freely and only commit physical
pages on first use, betting that not everything is touched at once. A VMM just
inherits that behaviour for guest RAM.

Why it matters: it is the economics of running many VMs. Guests are
provisioned for their *peak* ("give me 2 GiB") but idle near their *trough*
(a booted micro-VM touches maybe tens of MiB). Backing only what is touched lets
a host pack far more VMs than `sum(configured RAM) ≤ host RAM` would allow —
density is the whole point of micro-VMs, and overcommit is what makes the density
pay off. Firecracker/Lambda-style fleets lean on exactly this.

The bet can be lost. Overcommit is a gamble that the working sets won't *all*
peak together. Walk the failure through:

1. A guest writes a fresh GPA → EPT fault → KVM faults the HVA in our mapping →
   the host needs a new physical page.
2. If free RAM exists, it is handed over; RSS of our VMM process grows. Note
   *whose* RSS: guest RAM is just anonymous memory in the **VMM process**, so a
   busy guest shows up as one fat host process.
3. If RAM is exhausted, the host first **reclaims** — evicts page cache, and
   **swaps** anonymous pages (guest RAM included) out to disk. The guest keeps
   running, but a GPA access that hits a swapped-out page now blocks on disk I/O:
   throughput collapses into swap **thrashing**. The guest cannot tell; from
   inside, its "RAM" is simply mysteriously slow.
4. If there is no swap, or swap is also full, the kernel's **OOM killer** fires
   and kills a process to free memory. The likely victim is the VMM process with
   the huge anonymous RSS — i.e. **the whole VM dies**, abruptly, from the host
   side, even though no process *inside* the guest did anything wrong. (Contrast
   the in-guest case: if the guest fills *its own* RAM, the guest's own OOM killer
   runs inside the guest and the host never notices.)

So overcommit trades a real risk — host-side OOM, or thrashing — for density.
Production VMMs manage that risk rather than avoid it:

- **swap** on the host turns a hard OOM into graceful (slow) degradation.
- **virtio-balloon** (see below) and **free-page reporting** claw unused pages
  back from guests before pressure builds.
- **KSM** (kernel same-page merging) dedups identical guest pages — many VMs
  booting the same kernel share one physical copy.
- **overcommit accounting** (`vm.overcommit_memory`, and the `MAP_NORESERVE`
  flag) decides whether the kernel even *lets* a large mapping be created: by
  default Linux reserves swap space to honour a private anonymous mapping, and a
  mapping larger than RAM+swap can be refused up front. `MAP_NORESERVE` says
  "don't reserve, I'm overcommitting on purpose" — pushing the reckoning from
  `mmap` time to fault time (where it becomes the OOM path above). Hugepages
  (Lesson 19) change the page *size* but not any of this principle.

Skiff won't manage overcommit this lesson — we map one small region — but the
ingredients (anonymous, demand-paged, VMM-process RSS) are already here, which is
why the behaviour is worth understanding now.

#### Why anonymous + private, and what the other `mmap` modes are for

`mmap`'s behaviour is set by two independent choices, giving four combinations:

|               | `MAP_PRIVATE` (copy-on-write)        | `MAP_SHARED` (writes are shared)      |
|---------------|--------------------------------------|---------------------------------------|
| `MAP_ANONYMOUS` (no file) | **what we use**: zero-filled scratch RAM | shared zero-filled RAM (via `fork`, or a `memfd`) |
| file-backed   | file contents, writes kept private (COW) | writes go back to the file, visible to all mappers |

We want **anonymous + private**, and each half of that is a deliberate choice:

- **Anonymous** (`MAP_ANONYMOUS`) means "not backed by any file" — a pure block
  of RAM, zero-filled on first touch. That is exactly what guest RAM *is*:
  scratch memory with no on-disk identity. The alternative, **file-backed**,
  ties the region to a file: pages are read from it on fault and (for
  `MAP_SHARED`) written back. We have no such file and want none — a file would
  add disk I/O and a size-of-RAM file to manage for zero benefit.
- **Private** (`MAP_PRIVATE`) means writes stay in our process, copy-on-write.
  For an *anonymous* private mapping there is nothing to copy *from* except the
  shared zero page, so the net effect is simply private zero-filled RAM — again,
  exactly guest RAM.

**Why not file-backed *private*?** You *could* back guest RAM with a file
mapped `MAP_PRIVATE`, but it buys nothing: writes are COW, so they never reach
the file — the moment the guest writes a page, you hold a private anonymous copy
anyway, identical to what we get directly, plus a pointless backing file and its
read faults. File-backed private is for a different job: mapping a file you want
to *read* cheaply (and page in on demand) while any local scribbles stay yours —
e.g. how a program's executable text and initialized data are loaded. It is not
a RAM model.

**What would `MAP_SHARED` be good for, then?** Sharing the *same* physical guest
pages with another process. Anonymous private RAM is visible only to the VMM; a
shared mapping (file- or `memfd`-backed) lets a second process `mmap` the very
same pages. That is precisely what several real VMM features need:

- **Out-of-process device backends (vhost-user).** A separate process — a
  virtio-net, virtio-blk or **virtio-fs** daemon, or a userspace network/storage
  stack — must read and write the guest's buffers directly to do zero-copy I/O.
  It can only do that if guest RAM is shared memory it can also map. This is the
  usual reason production VMMs back guest RAM with a `memfd` instead of plain
  anonymous memory.
- **GPU / rendering** — relevant to this project's stretch goal. virtio-gpu with
  a host renderer (virglrenderer/venus) wants the guest's buffers mappable by the
  renderer process; shared guest memory is how.
- **Live migration and snapshotting** — a helper can map guest RAM to copy or
  dirty-track it.
- **Cross-VM shared memory** (e.g. `ivshmem`) — two guests share one region.

So the rule of thumb: **anonymous private** for self-contained guest RAM (where
we start and stay through Part III), and **shared, `memfd`-backed** guest RAM
when something outside the VMM process needs to see into the guest — a door we'll
open only if/when vhost-user or virtio-gpu makes us.

#### What if the guest frees memory? By default the host does not reclaim it

A guest freeing memory only means the *guest's* allocator marks those pages
reusable; nothing tells the host, so the physical page stays resident (still in
our RSS) until the VM exits and `Drop` `munmap`s the whole region. Closing that
gap needs explicit host↔guest cooperation, which is a later, optional feature:

- **virtio-balloon** — a guest driver hands specific pages back, and the device
  `madvise(MADV_DONTNEED)`s them so the host frees the physical pages (they
  re-fault to zero if touched again). Its *free-page-reporting* variant lets the
  guest volunteer pages it isn't using.
- The host can `madvise(MADV_FREE/DONTNEED)` ranges itself, but without the
  balloon it cannot know *which* guest pages are free.

Skiff has none of this yet: this lesson allocates one region, demand-paged by
the host, and frees it all at shutdown. A balloon device would be a virtio
addition after Part III.

### 3. KVM memory slots: `KVM_SET_USER_MEMORY_REGION`

A **memory slot** is one entry in a small table the VM keeps, mapping a
guest-physical range to a host-virtual address. We fill in a `#[repr(C)]` struct
and pass it to the VM fd:

```c
struct kvm_userspace_memory_region {
    __u32 slot;             /* which table entry (0, 1, 2, …) */
    __u32 flags;            /* 0 for us; e.g. read-only, dirty-logging later */
    __u64 guest_phys_addr;  /* GPA where this region starts */
    __u64 memory_size;      /* length in bytes (multiple of page size) */
    __u64 userspace_addr;   /* HVA: our mmap pointer */
};
```

This is our **first `_IOW` ioctl**: unlike Lesson 2's `_IO` calls that passed a
plain integer, here `arg` is a *pointer to a struct* the kernel reads. The
request number encodes the struct's size, which is why the encoding has to be
exact — hence a `#[repr(C)]` struct whose layout matches the kernel's byte for
byte. `KVM_SET_USER_MEMORY_REGION` is `_IOW(KVMIO, 0x46, kvm_userspace_memory_region)`;
with the struct at 32 bytes that is `0x4020_AE46` (a good value to hand-check
against the encoder from Lesson 2). This is the capability we probed as
`KVM_CAP_USER_MEMORY` in Lesson 2 — now we use it.

### 4. The vCPU and the `kvm_run` shared page

A vCPU is created by `KVM_CREATE_VCPU` on the VM fd, with the vCPU index as the
argument; it returns the third-level **vCPU fd**. From the host kernel's point
of view a vCPU is just a thread that, when it calls `KVM_RUN`, stops being an
ordinary thread and starts executing *guest* instructions directly on the real
CPU (in VMX non-root mode). It keeps running guest code until something it
cannot handle happens — then the CPU switches back to host mode and `KVM_RUN`
returns. That switch is a **VM exit**.

The kernel and our process need a fast, shared channel to pass exit details back
and arguments forth, without a syscall per field. That channel is the
**`kvm_run` struct**, a page the kernel allocates per vCPU that we `mmap` into
our address space. Its size is not fixed across kernel versions, which is why
Lesson 2 added `vcpu_mmap_size()` — we query the size, then `mmap` that many
bytes from the vCPU fd at offset 0. After each `KVM_RUN`, we read `exit_reason`
and the matching arm of its union to learn what happened.

```
         KVM_RUN (ioctl on vCPU fd)
   host ───────────────────────────▶ guest runs on the CPU
        ◀─────────────────────────── VM exit; kvm_run.exit_reason set
         we read kvm_run, service it, KVM_RUN again
```

### 5. Real mode: where a fresh vCPU starts

An x86 CPU — real or virtual — powers on in **16-bit real mode**, the same mode
the original 8086 used, for backward compatibility. Addresses are formed as
`segment << 4 + offset`: a 16-bit segment register (`cs`, `ds`, …) names a
64-byte-granular base, and a 16-bit offset is added. So `cs = 0x0000, ip =
0x1000` addresses physical `0x1000`. We exploit this: load our code at a low GPA,
set `cs.base = 0` and `rip` to that address, and the CPU starts fetching there.
(From Lesson 5 we leave real mode behind for 64-bit long mode, which needs page
tables and a GDT — not yet.)

KVM exposes two register files:

- **`kvm_regs`** — the general-purpose registers plus `rip` and `rflags`.
  Read/written with `KVM_GET_REGS` / `KVM_SET_REGS`.
- **`kvm_sregs`** — the "special" registers: segment registers (`cs`, `ss`, …),
  the GDT/IDT descriptors, and control registers (`cr0`–`cr4`, `efer`).
  Read/written with `KVM_GET_SREGS` / `KVM_SET_SREGS`.

To launch our program we read `sregs`, set `cs.base = 0` (and selector 0), write
it back, then set `regs.rip = <load addr>` and `regs.rflags = 0x2` (bit 1 is
reserved and must be 1). Both structs are `#[repr(C)]` mirrors of the kernel's;
getting a field offset wrong is silent corruption, so we lay them out carefully
and keep them in the `kvm` module.

### 6. Port I/O and the `KVM_EXIT_IO` exit

x86 has a separate I/O address space reached by the `in` and `out`
instructions — this is how the original IBM PC talked to devices, and it is how
the 16550 serial UART at `0x3f8` (COM1) is still addressed today. There is no
real UART in our VM, so when the guest executes `out dx, al` with `dx = 0x3f8`,
the CPU has nothing to send the byte to and **exits to us** with
`exit_reason = KVM_EXIT_IO`. The `io` arm of `kvm_run` tells us everything:

```c
struct {                 /* kvm_run.io */
    __u8  direction;     /* OUT (guest→host) or IN (host→guest) */
    __u8  size;          /* bytes per access: 1 here */
    __u16 port;          /* 0x3f8 */
    __u32 count;         /* number of accesses (string I/O); 1 here */
    __u64 data_offset;   /* where the data sits, as an offset into kvm_run */
} io;
```

For an `OUT`, the byte to write lives at `data_offset` bytes into the `kvm_run`
page; we read `size * count` bytes there and, for now, print them. This is a
preview of device emulation: in Lesson 4 a device **bus** will route ports to
handlers, and Lesson 7 builds a real 16550. Today we special-case `0x3f8`.

The other exit we expect is `KVM_EXIT_HLT`: the `hlt` instruction stops the
vCPU, which is our signal that the tiny program is done. Any other exit reason
this lesson treats as an error — we will fill them in as later lessons need them.

---

## Design & signatures

New `memory` module; `kvm` grows a `Vcpu` type and memory/vcpu methods on `Vm`.

```
skiff/src/
├── main.rs            # build memory, load code, create vCPU, run the loop
├── memory.rs          # GuestMemory: mmap-backed guest RAM
└── kvm/
    ├── mod.rs         # Vm::set_user_memory_region / create_vcpu; Vcpu; structs
    └── ioctl.rs       # (unchanged; now exercising _IOW/_IOR for real)
```

### `memory.rs`

```rust
/// A single mmap-backed region of guest RAM, owning the mapping.
pub struct GuestMemory {
    ptr: *mut u8,     // host-virtual address from mmap (never leaves this module)
    len: usize,       // size in bytes, page-aligned
}

#[derive(Debug)]
pub enum MemoryError {
    Mmap(io::Error),
    OutOfBounds { addr: u64, len: usize, region: usize },
}

impl GuestMemory {
    /// mmap `size` bytes (rounded up to a page) of anonymous, private RAM.
    pub fn new(size: usize) -> Result<Self, MemoryError>;

    /// Host-virtual base, for handing to KVM as `userspace_addr` only.
    pub fn host_addr(&self) -> u64;
    pub fn size(&self) -> usize;

    /// Bounds-checked copy in/out, addressed by guest-physical offset.
    pub fn write(&self, gpa: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    pub fn read(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemoryError>;
}

impl Drop for GuestMemory { /* munmap */ }
```

### `kvm/mod.rs` additions

```rust
// #[repr(C)] mirrors of the kernel structs (layout must match exactly).
#[repr(C)] pub struct KvmUserspaceMemoryRegion { slot, flags, guest_phys_addr,
                                                 memory_size, userspace_addr }
#[repr(C)] pub struct KvmRegs  { /* rax..r15, rip, rflags */ }
#[repr(C)] pub struct KvmSegment { base, limit, selector, type_, present, … }
#[repr(C)] pub struct KvmSregs { /* cs, ds, …, gdt, idt, cr0..cr4, efer, … */ }

/// Decoded result of one KVM_RUN.
pub enum VcpuExit {
    Io { port: u16, direction: u8, size: u8, data: Vec<u8> }, // or a borrow
    Hlt,
    Other(u32),   // exit_reason we don't handle yet
}

impl Vm {
    pub fn set_user_memory_region(&self, slot: u32, gpa: u64,
                                  mem: &GuestMemory) -> Result<(), Error>;
    pub fn create_vcpu(&self, id: u32) -> Result<Vcpu, Error>;
}

pub struct Vcpu { fd: OwnedFd, run: *mut KvmRun, run_size: usize } // mmap'd page
impl Vcpu {
    pub fn get_regs(&self)  -> Result<KvmRegs, Error>;
    pub fn set_regs(&self,  r: &KvmRegs)  -> Result<(), Error>;
    pub fn get_sregs(&self) -> Result<KvmSregs, Error>;
    pub fn set_sregs(&self, s: &KvmSregs) -> Result<(), Error>;
    pub fn run(&mut self)   -> Result<VcpuExit, Error>; // one KVM_RUN, decoded
}
impl Drop for Vcpu { /* munmap the kvm_run page */ }
```

New ioctl request numbers (all via the Lesson 2 encoder):
`KVM_CREATE_VCPU = _IO(KVMIO, 0x41)`, `KVM_RUN = _IO(KVMIO, 0x80)`,
`KVM_SET_USER_MEMORY_REGION = _IOW(KVMIO, 0x46, …)`,
`KVM_GET_REGS/SET_REGS = _IOR/_IOW(KVMIO, 0x81/0x82, KvmRegs)`,
`KVM_GET_SREGS/SET_SREGS = _IOR/_IOW(KVMIO, 0x83/0x84, KvmSregs)`.

### The guest program (hand-assembled)

Prints `H` then halts. Documented opcode by opcode:

```
B0 48        mov al, 0x48     ; 'H'
BA F8 03     mov dx, 0x03F8   ; COM1 data port
EE           out dx, al       ; write AL to port DX  → KVM_EXIT_IO
F4           hlt              ;                       → KVM_EXIT_HLT
```

Loaded at GPA `0x1000`; `cs.base = 0`, `rip = 0x1000`, `rflags = 0x2`.
(Decision below: we may extend it to emit a short string via a loop.)

### `main.rs` (thin driver, run loop inline)

```
Kvm::new → create_vm → GuestMemory::new(1 MiB)
write code at 0x1000 → vm.set_user_memory_region(0, 0, &mem)
vcpu = vm.create_vcpu(0)
set sregs (cs.base=0) and regs (rip=0x1000, rflags=2)
loop { match vcpu.run()? {
    Io { port: 0x3f8, direction: OUT, data, .. } => sink.write(&data),
    Hlt => break,
    other => return Err(...),
}}
```

The PIO sink is `impl Write` (stdout in `main`, a `Vec<u8>` in the test) so the
byte stream can be asserted. A real UART and a device bus come in Lessons 4/7.

---

## Decisions to review

1. **RAM size:** hard-code a small region (1 MiB) this lesson; CLI-configurable
   size arrives in Lesson 16. (Recommended.)
2. **PIO output:** route the written bytes through an `impl Write` sink — stdout
   in `main`, a buffer in the integration test — rather than printing directly,
   so the test can assert exact output. (Recommended.)
3. **Guest program:** single char `H` (simplest), or a short loop that prints a
   few characters to make the I/O exit loop visible. (Recommended: start with
   `H`, mention the loop variant.)
4. **`kvm_run` access:** define a `#[repr(C)]` mirror of `kvm_run` large enough
   to reach `exit_reason` and the `io` union arm, and read the IO data via
   `data_offset`. (The alternative — offsets by hand — is more error-prone.)
5. **Work mode:** same as Lessons 1–2 — I implement, you review. (Recommended.)

## Rust concepts in this lesson

- `mmap`/`munmap` FFI, a raw pointer owned by an RAII type, and `Drop`.
- `#[repr(C)]` structs and why field order/size must match the kernel exactly;
  reading a C tagged union (`kvm_run`) from Rust safely.
- Keeping raw pointers *inside* a module and exposing only bounds-checked
  accessors (the `memory` boundary CLAUDE.md asks for).
- Casting between a mapped region and `&[u8]`/`&mut [u8]` slices soundly.
- `&mut self` on `run()` and why the exit borrows from the shared page.

## How to test

Unit tests (no hardware, run in CI):

- `GuestMemory`: a write then read round-trips; an access past the end returns
  `OutOfBounds`; a zero-length region is rejected or handled as specified.
- ioctl encoding: add `KVM_SET_USER_MEMORY_REGION == 0x4020_AE46` to the
  Lesson 2 encoding test (hand-checked from the bit diagram).
- The guest-program bytes are the documented constants (guards against edits).

Integration test (needs `/dev/kvm`; `#[ignore]`, run with
`cargo test -- --ignored`):

- Full flow: build memory, load the program, run the loop with a `Vec` sink,
  and assert the sink contains `b"H"` and the loop ended on `Hlt`.

| Check | Command | Expected |
|---|---|---|
| Builds, lints, unit tests | `cargo clippy --all-targets -- -D warnings && cargo test` | clean, all pass |
| Runs the guest | `cargo test -- --ignored` | prints `H`, halts |
| End to end | `cargo run` | prints `H` then exits 0 |

## Student review checklist

- [ ] Trace a guest load from GPA through the memory slot to a host byte, in
      your own words; say what happens when no slot covers the GPA.
- [ ] Explain why guest RAM is `mmap`ed, not a `Vec`, and who calls `munmap`.
- [ ] Say what memory overcommit is, why it is worth the risk, and what happens
      on the host when overcommitted guests all peak at once.
- [ ] Justify `MAP_ANONYMOUS | MAP_PRIVATE` for guest RAM, and name one case that
      would instead want shared, `memfd`-backed guest memory.
- [ ] Hand-derive `KVM_SET_USER_MEMORY_REGION`'s request number and confirm the
      `_IOW` direction/size bits.
- [ ] Explain what the `kvm_run` page is, why its size is queried separately,
      and how a VM exit communicates through it.
- [ ] Explain how `cs.base` and `rip` place execution at `0x1000` in real mode.
- [ ] Follow one `out dx, al` from the guest to our PIO handler and back into
      `KVM_RUN`.
- [ ] `cargo test` (unit) and `cargo test -- --ignored` (hardware) both green.
