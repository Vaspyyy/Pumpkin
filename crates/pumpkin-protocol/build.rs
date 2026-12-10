use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(pumpkin_libdeflate)");
    println!("cargo::rerun-if-env-changed=PUMPKIN_DISABLE_LIBDEFLATE");
    println!("cargo::rerun-if-env-changed=PKG_CONFIG_PATH");

    if std::env::var_os("PUMPKIN_DISABLE_LIBDEFLATE").is_some() {
        return;
    }

    if let Ok(output) = Command::new("pkg-config")
        .args(["--libs", "libdeflate"])
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for token in stdout.split_whitespace() {
            if let Some(dir) = token.strip_prefix("-L") {
                println!("cargo::rustc-link-search=native={dir}");
            } else if let Some(lib) = token.strip_prefix("-l") {
                println!("cargo::rustc-link-lib={lib}");
            }
        }
        println!("cargo::rustc-cfg=pumpkin_libdeflate");
    }
}
