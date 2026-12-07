use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=VIRGLRENDERER_LIB_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist_lib = std::env::var_os("VIRGLRENDERER_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../../target/virglrenderer-dist/lib"));

    if dist_lib.exists() {
        println!("cargo:rustc-link-search=native={}", dist_lib.display());
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dist_lib.display());
    }
    let angle_dir = std::env::var_os("ANGLE_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../../target/angle-dist"));
    if angle_dir.exists() {
        println!("cargo:rustc-link-search=native={}", angle_dir.display());
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", angle_dir.display());
        println!("cargo:rustc-link-lib=dylib=EGL");
        println!("cargo:rustc-link-lib=dylib=GLESv2");
    }
    println!("cargo:rustc-link-lib=dylib=virglrenderer");
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rustc-link-lib=framework=OpenGL");
        println!("cargo:rustc-link-lib=framework=IOSurface");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
}
