fn main() {
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    let libkrun = std::env::var_os("CARGO_FEATURE_LIBKRUN").is_some();
    if macos && libkrun {
        // The packaged tarball ships libkrun.dylib under @rpath at ../lib
        // relative to the binary; Homebrew's lib dir covers dev builds.
        println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path/../lib");
        println!("cargo:rustc-link-search=native=/opt/homebrew/lib");
    }
}
