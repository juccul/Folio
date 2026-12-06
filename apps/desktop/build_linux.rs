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
}
