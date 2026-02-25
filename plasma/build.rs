fn main() {
    // Pass the linker script as an absolute path so it works regardless of
    // whatever directory cargo happens to invoke the linker from.
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg=-T{dir}/link.ld");
    println!("cargo:rustc-link-arg=--nmagic");
    println!("cargo:rerun-if-changed=link.ld");
}
