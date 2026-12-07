use std::path::PathBuf;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    for rel in [
        "../../target/angle-dist",
        "../../target/virglrenderer-dist/lib",
    ] {
        let dir = manifest_dir.join(rel);
        if dir.exists() {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        }
    }
    for zstd_dir in ["/usr/local/opt/zstd/lib", "/opt/homebrew/opt/zstd/lib"] {
        if std::path::Path::new(zstd_dir).exists() {
            println!("cargo:rustc-link-search=native={zstd_dir}");
            break;
        }
    }
    println!("cargo:rustc-link-lib=zstd");
}
