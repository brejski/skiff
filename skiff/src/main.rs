//! The `skiff` binary.
//!
//! All the real work lives in the library crate (`skiff::…`, see `src/lib.rs`).
//! This file is only the command-line front end: it calls the library, reports
//! the outcome to the terminal, and expresses success or failure as a process
//! exit code so the shell (and CI) can tell them apart.

use std::process::ExitCode;

use skiff::{KVM_DEVICE, open_kvm};

/// `main` only reports: the work lives in [`skiff::open_kvm`], and the exit
/// status is expressed with [`ExitCode`] so the shell can tell success from
/// failure.
fn main() -> ExitCode {
    match open_kvm() {
        Ok(kvm) => {
            println!("KVM is available at {KVM_DEVICE}");
            // Dropping the File closes the descriptor. Explicit here only to
            // show where it happens; it would happen at end of scope anyway.
            drop(kvm);
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!("hint: {}", err.hint());
            ExitCode::FAILURE
        }
    }
}
