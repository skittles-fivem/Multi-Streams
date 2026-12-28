//! Gives the programs of this crate a main thread with 8 MB of stack.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // GPUI lays out and draws nested parts by recursion, on the main thread. Windows gives that
    // 1 MB, which a dialog over the full window used up in a debug build. Only the address range
    // is reserved: memory is used as before.
    for part in ["bins", "tests", "examples"] {
        println!("cargo:rustc-link-arg-{part}=/STACK:8388608");
    }
}
