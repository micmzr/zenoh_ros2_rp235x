//! This build script copies the `memory.x` file from the crate root into
//! a directory where the linker can always find it at build time.
//! For many projects this is optional, as the linker always searches the
//! project root directory -- wherever `Cargo.toml` is. However, if you
//! are using a workspace or have a more complicated build setup, this
//! build script becomes required. Additionally, by requesting that
//! Cargo re-run the build script whenever `memory.x` is changed,
//! updating `memory.x` ensures a rebuild of the application with the
//! new memory settings.

use std::env;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    // Put `memory.x` in our output directory and ensure it's
    // on the linker search path.
    let out = &PathBuf::from(env::var_os("OUT_DIR").unwrap());
    File::create(out.join("memory.x"))
        .unwrap()
        .write_all(include_bytes!("memory.x"))
        .unwrap();
    println!("cargo:rustc-link-search={}", out.display());

    // By default, Cargo will re-run a build script whenever
    // any file in the project changes. By specifying `memory.x`
    // here, we ensure the build script is only re-run when
    // `memory.x` is changed.
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-changed=config.json");

    println!("cargo:rustc-link-arg-bins=--nmagic");
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rustc-link-arg-bins=-Tdefmt.x");

    let json = fs::read_to_string("config.json").unwrap_or_else(|_| {
        panic!(
            "\n\n\
             config.json not found.\n\
             Copy config.json.example to config.json and set router_addr.\n\
             This file is git-ignored and will not be committed.\n"
        )
    });

    let ssid = extract_str(&json, "ssid")
        .unwrap_or_else(|| panic!("wifi_config.json: missing or invalid \"ssid\" field"));
    let password = extract_str(&json, "password")
        .unwrap_or_else(|| panic!("wifi_config.json: missing or invalid \"password\" field"));
    let router_addr = extract_str(&json, "router_addr").unwrap_or_else(|| {
        panic!(
            "config.json: missing \"router_addr\" field.\n\
             Example: \"router_addr\": \"192.168.1.1:7447\""
        )
    });
    
    println!("cargo:rustc-env=WIFI_SSID={ssid}");
    println!("cargo:rustc-env=WIFI_PASSWORD={password}");
    println!("cargo:rustc-env=ZENOH_ROUTER_ADDR={router_addr}");
}

/// Extract the string value for `key` from a simple flat JSON object.
fn extract_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let start = json.find(needle.as_str())? + needle.len();
    let after_key = json[start..].trim_start();
    let after_colon = after_key.strip_prefix(':')?.trim_start();
    let inner = after_colon.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(&inner[..end])
}
