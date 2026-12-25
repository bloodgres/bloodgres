use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=BLOODGRES_LIB_DIR");

    // Allow docs.rs builds without native staticlib present.
    if env::var_os("DOCS_RS").is_some() {
        return;
    }

    let lib_dir = if let Some(dir) = env::var_os("BLOODGRES_LIB_DIR") {
        PathBuf::from(dir)
    } else {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        manifest_dir.join("../../blood/target")
    };

    let archive = lib_dir.join("libbloodgres.a");
    println!("cargo:rerun-if-changed={}", archive.display());

    if !archive.exists() {
        panic!(
            "libbloodgres.a not found at {}. Build it first with:\n  cd blood && blood build bloodgres_cabi --release --opt z --emit staticlib --rt-prefix bloodgres --emit-header target/include/bloodgres.h -o target/libbloodgres.a",
            archive.display()
        );
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=bloodgres");

    #[cfg(target_os = "linux")]
    {
        println!("cargo:rustc-link-lib=dylib=pthread");
        println!("cargo:rustc-link-lib=dylib=dl");
        println!("cargo:rustc-link-lib=dylib=m");
    }
}
