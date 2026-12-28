//! Puts the git commit and the time of the build into `kiln-build`.

#[path = "src/checkout.rs"]
mod checkout;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/checkout.rs");
    println!("cargo:rerun-if-env-changed=KILN_BUILD_TIME");
    let built_at = match std::env::var("KILN_BUILD_TIME") {
        Ok(seconds) => seconds
            .parse()
            .expect("KILN_BUILD_TIME is in seconds since 1970"),
        Err(_) => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    };
    println!("cargo:rustc-env=KILN_BUILT_AT={built_at}");
    let krate = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    if let Some(checkout) = checkout::find(&krate) {
        println!("cargo:rustc-env=KILN_COMMIT={}", checkout.commit);
        for file in checkout.changes_with {
            println!("cargo:rerun-if-changed={}", file.display());
        }
    }
}
