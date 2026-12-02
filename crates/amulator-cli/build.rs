use std::path::PathBuf;

fn main() {
    println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../lib");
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
}
