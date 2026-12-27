//! The `skiff` binary.
//!
//! All the real work lives in the library crate (`skiff::…`, see `src/lib.rs`).
//! This file is the command-line front end: it opens KVM, prints a few facts
//! about it, creates a VM, and maps the outcome to a process exit code so the
//! shell (and CI) can tell success from failure.

use std::process::ExitCode;

use skiff::kvm::{Error, Kvm, KVM_CAP_NR_VCPUS, KVM_CAP_USER_MEMORY};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            if let Some(hint) = err.hint() {
                eprintln!("hint: {hint}");
            }
            ExitCode::FAILURE
        }
    }
}

/// Do the work, returning the module's error type. Keeping this out of `main`
/// lets us use `?` and keeps `main` to just reporting and the exit code.
fn run() -> Result<(), Error> {
    let kvm = Kvm::new()?;

    let version = kvm.api_version()?;
    println!("KVM API version: {version}");

    let user_memory = kvm.check_extension(KVM_CAP_USER_MEMORY)? > 0;
    println!(
        "KVM_CAP_USER_MEMORY: {}",
        if user_memory { "yes" } else { "no" }
    );

    let nr_vcpus = kvm.check_extension(KVM_CAP_NR_VCPUS)?;
    println!("recommended max vCPUs: {nr_vcpus}");

    let mmap_size = kvm.vcpu_mmap_size()?;
    println!("vCPU mmap size: {mmap_size} bytes");

    let vm = kvm.create_vm()?;
    println!("VM created (fd {})", vm.as_raw_fd());

    Ok(())
}
