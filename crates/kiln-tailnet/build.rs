//! With the `tailscale` feature, builds `go/` (Tailscale's tsnet plus Kiln's shim) as a C archive
//! and links it. Needs Go 1.27.4 or newer on PATH, or `KILN_GO` naming the `go` binary. The first
//! build downloads the Go modules pinned in `go/go.sum`.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=KILN_GO");
    println!("cargo:rerun-if-changed=go/go.mod");
    println!("cargo:rerun-if-changed=go/go.sum");
    println!("cargo:rerun-if-changed=go/kiln_tailnet.go");
    if std::env::var_os("CARGO_FEATURE_TAILSCALE").is_none() {
        return;
    }
    let go = std::env::var("KILN_GO").unwrap_or_else(|_| "go".to_owned());
    let found = Command::new(&go).arg("version").output();
    if !found.as_ref().is_ok_and(|out| out.status.success()) {
        panic!(
            "kiln-tailnet's `tailscale` feature builds Tailscale's tsnet with Go 1.27.4 or newer, \
             and `{go}` did not run. Install Go (https://go.dev/dl/) or set KILN_GO to its `go` \
             binary, or build without the feature."
        );
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    let goarch = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => panic!("kiln-tailnet: no Go architecture for {other}"),
    };
    let mut build = Command::new(&go);
    build
        .current_dir(manifest.join("go"))
        .args(["build", "-trimpath", "-buildmode=c-archive"])
        // No log upload to Tailscale (logtail); the node logs nothing unless asked.
        .args(["-tags", "ts_omit_logtail"])
        .arg("-o")
        .arg(out.join("libkilntailnet.a"))
        .arg(".")
        .env("CGO_ENABLED", "1")
        .env("GOOS", &target_os)
        .env("GOARCH", goarch)
        .env("GOFLAGS", "-mod=readonly");
    if target_os == "macos" {
        build.env("GOOS", "darwin");
        let target = std::env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "12.0".into());
        build
            .env("MACOSX_DEPLOYMENT_TARGET", &target)
            .env("CGO_CFLAGS", format!("-mmacosx-version-min={target}"));
    }
    let status = build.status().expect("running go build");
    assert!(status.success(), "go build of kiln-tailnet/go failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=kilntailnet");
    match target_os.as_str() {
        "macos" => {
            for framework in ["CoreFoundation", "Security", "IOKit"] {
                println!("cargo:rustc-link-lib=framework={framework}");
            }
            println!("cargo:rustc-link-lib=resolv");
        }
        _ => {
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=dl");
            println!("cargo:rustc-link-lib=resolv");
        }
    }
}
