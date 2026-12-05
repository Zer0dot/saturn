fn main() {
    // Release version when the pipeline sets it, else the crate version.
    // An empty var is Ok(""), not Err, so it must fall back too.
    let version = std::env::var("SATURN_RELEASE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=SATURN_VERSION={version}");
    println!("cargo:rerun-if-env-changed=SATURN_RELEASE_VERSION");

    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    let libkrun = std::env::var_os("CARGO_FEATURE_LIBKRUN").is_some();
    if macos && libkrun {
        // The packaged tarball ships libkrun.dylib under @rpath at ../lib
        // relative to the binary; Homebrew's lib dir covers dev builds.
        println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path/../lib");
        println!("cargo:rustc-link-search=native=/opt/homebrew/lib");
    }
}
