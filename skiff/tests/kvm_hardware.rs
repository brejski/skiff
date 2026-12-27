//! Integration test that talks to real KVM.
//!
//! It needs `/dev/kvm`, so it is `#[ignore]`d and runs only on request:
//!
//! ```sh
//! cargo test -- --ignored
//! ```
//!
//! This keeps the ordinary `cargo test` (and CI) hardware-independent. It lives
//! in `tests/`, so it can only use the library crate's public API — which is
//! exactly the boundary Part VI will swap for rust-vmm.

use skiff::kvm::{KVM_API_VERSION, KVM_CAP_USER_MEMORY, Kvm};

#[test]
#[ignore = "requires /dev/kvm"]
fn talks_to_real_kvm() {
    let kvm = Kvm::new().expect("open /dev/kvm");

    assert_eq!(
        kvm.api_version().expect("read API version"),
        KVM_API_VERSION
    );

    assert!(
        kvm.check_extension(KVM_CAP_USER_MEMORY)
            .expect("check KVM_CAP_USER_MEMORY")
            > 0,
        "userspace memory regions should be supported"
    );

    assert!(
        kvm.vcpu_mmap_size().expect("vcpu mmap size") >= 4096,
        "the kvm_run region should be at least one page"
    );

    kvm.create_vm().expect("create a VM");
}
