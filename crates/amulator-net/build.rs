use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if std::env::var_os("CARGO_CFG_UNIX").is_none() {
        return;
    }
    if let Ok(output) = Command::new("pkg-config")
        .args(["--libs-only-L", "--libs-only-l", "slirp"])
        .output()
    {
        if output.status.success() {
            let flags = String::from_utf8_lossy(&output.stdout);
            for tok in flags.split_whitespace() {
                if let Some(dir) = tok.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={dir}");
                } else if let Some(lib) = tok.strip_prefix("-l") {
                    println!("cargo:rustc-link-lib={lib}");
                }
            }
            return;
        }
    }
    println!("cargo:rustc-link-search=native=/usr/local/opt/libslirp/lib");
    println!("cargo:rustc-link-search=native=/opt/homebrew/opt/libslirp/lib");
    println!("cargo:rustc-link-lib=slirp");
}
