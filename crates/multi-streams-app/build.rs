//! Gives the programs of this crate a main thread with 8 MB of stack, and has them load Windows' own
//! libraries only from where Windows keeps them.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // GPUI lays out and draws nested parts by recursion, on the main thread. Windows gives that
    // 1 MB, which a dialog over the full window used up in a debug build. Only the address range
    // is reserved: memory is used as before.
    for part in ["bins", "tests", "examples"] {
        println!("cargo:rustc-link-arg-{part}=/STACK:8388608");
        // Only System32 is looked in. Else a file called dwmapi.dll beside the program, in a folder
        // with downloads for one, would run inside it at its next start.
        println!("cargo:rustc-link-arg-{part}=/DEPENDENTLOADFLAG:0x800");
    }
    // These bring in others of Windows' libraries, which that doesn't reach, and which would be
    // looked for beside the program too (cryptbase.dll, icu.dll). So they are loaded at their first
    // use, when `main` has seen to it that nothing is.
    for library in ["advapi32", "dcomp", "icuuc", "propsys", "uiautomationcore"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{library}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
