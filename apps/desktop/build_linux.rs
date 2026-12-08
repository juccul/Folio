pub fn link_libraries() {
    use std::{env, fs, path::Path};
    let out = env::var("OUT_DIR").unwrap();
    let dir = Path::new(&out).join("native");
    fs::create_dir_all(&dir).unwrap();
    let multiarch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "/usr/lib/aarch64-linux-gnu",
        _ => "/usr/lib/x86_64-linux-gnu",
    };
    for lib in ["xkbcommon", "xkbcommon-x11", "xcb", "stdc++"] {
        for parent in ["/usr/lib64", multiarch, "/usr/lib"] {
            let source = Path::new(parent).join(format!("lib{lib}.so.0"));
            let source = if source.exists() {
                source
            } else {
                if lib == "stdc++" {
                    Path::new(parent).join("libstdc++.so.6")
                } else {
                    Path::new(parent).join(format!("lib{lib}.so.1"))
                }
            };
            let dest = dir.join(format!("lib{lib}.so"));
            if source.exists() {
                if fs::symlink_metadata(&dest).is_ok() {
                    if dest.exists() {
                        break;
                    }
                    let _ = fs::remove_file(&dest);
                }
                std::os::unix::fs::symlink(source, &dest).unwrap();
                break;
            }
        }
    }
    println!("cargo:rustc-link-search=native={}", dir.display());
    enable_fast_linker();
}

/// Prefer `mold` or rustc's bundled `rust-lld` over GNU `ld.bfd` on Linux when
/// the user has not chosen a linker explicitly. Cuts binary and test link times
/// dramatically while falling back cleanly if unavailable.
fn enable_fast_linker() {
    use std::{env, path::PathBuf, process::Command};
    if let Ok(flags) = env::var("CARGO_ENCODED_RUSTFLAGS")
        && (flags.contains("fuse-ld=") || flags.contains("linker="))
    {
        return;
    }
    if env::var_os("FOLIO_DEFAULT_LINKER").is_some() {
        return;
    }
    // Try rustc's bundled `gcc-ld/ld.lld` (ships with rustup toolchains).
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let target = match env::var("TARGET") {
        Ok(t) => t,
        Err(_) => return,
    };
    if env::var("HOST").ok().as_deref() != Some(target.as_str()) {
        return;
    }
    let Ok(out) = Command::new(rustc).args(["--print", "sysroot"]).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let gcc_ld = PathBuf::from(sysroot)
        .join("lib")
        .join("rustlib")
        .join(target)
        .join("bin")
        .join("gcc-ld");
    if gcc_ld.join("ld.lld").is_file() {
        println!("cargo:rustc-link-arg=-B{}", gcc_ld.display());
        println!("cargo:rustc-link-arg=-fuse-ld=lld");
    }
}
