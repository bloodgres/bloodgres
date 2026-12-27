//! Finds and links the native Bloodgres library. This script never uses the network.
//!
//! The first match wins:
//!
//! 1. `DOCS_RS`: link nothing.
//! 2. `BLOODGRES_LIB_DIR`: a directory that holds the library.
//! 3. `BLOODGRES_PREBUILT_DIR`: an unpacked prebuilt platform package.
//! 4. `../../blood/target` in a repository checkout (after `./scripts/build-native.sh`).
//! 5. The `from-source` feature: run `blood build` into `OUT_DIR`.
//! 6. A prebuilt platform crate dependency (`DEP_BLOODGRES_PREBUILT_<TARGET>_LIB_DIR`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Target {
    os: String,
    env: String,
    arch: String,
    triple: String,
    host: String,
}

/// A file that satisfies the link, and the `rustc-link-lib` directive it needs.
struct Candidate {
    file: &'static str,
    kind: &'static str,
    name: &'static str,
}

const STATIC: Candidate = Candidate {
    file: "libbloodgres.a",
    kind: "static",
    name: "bloodgres",
};

const MACOS_DYLIB: Candidate = Candidate {
    file: "libbloodgres.dylib",
    kind: "dylib",
    name: "bloodgres",
};

// The link name has to match the import library that is on disk.
const WINDOWS_DLL_LIB: Candidate = Candidate {
    file: "bloodgres.dll.lib",
    kind: "dylib",
    name: "bloodgres.dll",
};

const WINDOWS_LIB: Candidate = Candidate {
    file: "bloodgres.lib",
    kind: "dylib",
    name: "bloodgres",
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // These come before the `DOCS_RS` return: without them a documentation build would stay
    // cached and a later real build would not link.
    for var in [
        "DOCS_RS",
        "BLOODGRES_LIB_DIR",
        "BLOODGRES_PREBUILT_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    if env::var_os("DOCS_RS").is_some() {
        return;
    }

    let target = Target::from_env();
    let candidates = candidates(&target);

    if let Some(dir) = env_path("BLOODGRES_LIB_DIR") {
        link_required(&dir, "BLOODGRES_LIB_DIR", &target, candidates);
        return;
    }

    if let Some(dir) = env_path("BLOODGRES_PREBUILT_DIR") {
        // Accept both the root of a prebuilt package and its `lib` directory.
        let lib = dir.join("lib");
        let dir = if lib.is_dir() { lib } else { dir };
        link_required(&dir, "BLOODGRES_PREBUILT_DIR", &target, candidates);
        return;
    }

    let manifest_dir = PathBuf::from(env_string("CARGO_MANIFEST_DIR"));
    let blood_dir = manifest_dir.join("../../blood");
    // Only a repository checkout has this file. A copy of the crate in the Cargo registry must
    // not pick up whatever happens to sit two directories above it.
    let in_checkout = blood_dir.join("workspace.blood").is_file();
    // A cross build must not pick up the library that was built for the host.
    let workspace_dir = if target.triple == target.host {
        blood_dir.join("target")
    } else {
        blood_dir.join("target").join(&target.triple)
    };
    if in_checkout {
        println!("cargo:rerun-if-changed={}", workspace_dir.display());
        if let Some(found) = find(&workspace_dir, candidates) {
            watch(&workspace_dir, found);
            link(&workspace_dir, found, &target);
            return;
        }
    }

    if env::var_os("CARGO_FEATURE_FROM_SOURCE").is_some() {
        assert!(
            in_checkout,
            "the `from-source` feature needs the Blood sources, which are only in a git checkout \
             of https://github.com/bloodgres/bloodgres (they are not in the published \
             crate). Use a git or path dependency, or set BLOODGRES_LIB_DIR."
        );
        let out_dir = build_from_source(&blood_dir, &target);
        link(&out_dir, &STATIC, &target);
        return;
    }

    let triple_key = target.triple.to_uppercase().replace(['-', '.'], "_");
    for var in [
        format!("DEP_BLOODGRES_PREBUILT_{triple_key}_LIB_DIR"),
        "DEP_BLOODGRES_PREBUILT_LIB_DIR".to_owned(),
    ] {
        if let Some(dir) = env_path(&var) {
            link_required(&dir, &var, &target, candidates);
            return;
        }
    }

    let checkout_hint = if in_checkout {
        format!(
            "\n  - in this checkout, run scripts/build-native.sh{} (looked in {})",
            if target.triple == target.host {
                String::new()
            } else {
                format!(" --target {}", target.triple)
            },
            workspace_dir.display()
        )
    } else {
        String::new()
    };
    panic!(
        "no Bloodgres native library for {}. Do one of:\n  - set BLOODGRES_LIB_DIR to the \
         absolute path of a directory that holds {}\n  - set BLOODGRES_PREBUILT_DIR to an \
         unpacked bloodgres-lib-{} package{checkout_hint}\n  - enable the `from-source` feature \
         (git checkout and Blood 0.0.23 required)\nSee docs/PACKAGING.md.",
        target.triple,
        file_names(candidates),
        target.triple,
    );
}

impl Target {
    /// The target being built for, which is not the host when cross-compiling.
    fn from_env() -> Self {
        Self {
            os: env_string("CARGO_CFG_TARGET_OS"),
            env: env_string("CARGO_CFG_TARGET_ENV"),
            arch: env_string("CARGO_CFG_TARGET_ARCH"),
            triple: env_string("TARGET"),
            host: env_string("HOST"),
        }
    }
}

fn candidates(target: &Target) -> &'static [Candidate] {
    match (
        target.os.as_str(),
        target.env.as_str(),
        target.arch.as_str(),
    ) {
        ("linux", "gnu" | "musl", _) | ("macos", _, "aarch64") => &[STATIC],
        ("macos", _, "x86_64") => &[STATIC, MACOS_DYLIB],
        ("windows", _, _) => &[WINDOWS_DLL_LIB, WINDOWS_LIB],
        _ => panic!(
            "Bloodgres has no native library for {}. Supported: Linux (glibc or musl), macOS, \
             and Windows (experimental). See docs/PACKAGING.md.",
            target.triple
        ),
    }
}

fn find(dir: &Path, candidates: &'static [Candidate]) -> Option<&'static Candidate> {
    candidates.iter().find(|c| dir.join(c.file).is_file())
}

/// Link from a directory the user or a dependency named. A missing library there is an error,
/// never a reason to fall back to another one.
fn link_required(dir: &Path, source: &str, target: &Target, candidates: &'static [Candidate]) {
    // Relative paths are relative to this crate's directory, where Cargo runs build scripts.
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Some(found) = find(&dir, candidates) else {
        panic!(
            "{source} points at {}, which has no {} for {}",
            dir.display(),
            file_names(candidates),
            target.triple
        );
    };
    watch(&dir, found);
    link(&dir, found, target);
}

/// Rerun when the library is replaced. Not for one this script builds itself: a file written
/// during the run is always newer than the run, so the script would rebuild it every time.
fn watch(dir: &Path, library: &Candidate) {
    println!(
        "cargo:rerun-if-changed={}",
        dir.join(library.file).display()
    );
}

fn link(dir: &Path, library: &Candidate, target: &Target) {
    let search_dir = if library.kind == "dylib" {
        stage_shared_library(dir, library, target)
    } else {
        dir.to_path_buf()
    };
    println!("cargo:rustc-link-search=native={}", search_dir.display());
    println!("cargo:rustc-link-lib={}={}", library.kind, library.name);

    if target.os == "linux" && target.env == "gnu" {
        for lib in ["pthread", "dl", "m"] {
            println!("cargo:rustc-link-lib=dylib={lib}");
        }
    }
    if target.os == "macos" {
        check_deployment_target();
    }
}

/// Copy a shared library into `OUT_DIR`. Cargo adds search paths under its target directory to
/// the loader path for `cargo run` and `cargo test`, but no others. Programs started any other
/// way still need the DLL or dylib somewhere the system loader looks.
fn stage_shared_library(dir: &Path, library: &Candidate, target: &Target) -> PathBuf {
    let out_dir = PathBuf::from(env_string("OUT_DIR"));
    let mut files = vec![library.file];
    if target.os == "windows" {
        if dir.join("bloodgres.dll").is_file() {
            println!(
                "cargo:rerun-if-changed={}",
                dir.join("bloodgres.dll").display()
            );
            files.push("bloodgres.dll");
        } else {
            println!(
                "cargo:warning=bloodgres.dll is not next to {}; programs will fail to start \
                 unless it is on PATH",
                library.file
            );
        }
    }
    for file in files {
        if let Err(error) = fs::copy(dir.join(file), out_dir.join(file)) {
            panic!(
                "could not copy {file} from {} to OUT_DIR: {error}",
                dir.display()
            );
        }
    }
    out_dir
}

/// Blood builds arm64 macOS code for macOS 15 and newer.
fn check_deployment_target() {
    let version = env::var("MACOSX_DEPLOYMENT_TARGET").ok();
    let major = version
        .as_deref()
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.parse::<u32>().ok());
    if major.is_none_or(|major| major < 15) {
        println!(
            "cargo:warning=Bloodgres needs macOS 15.0 or newer; set MACOSX_DEPLOYMENT_TARGET=15.0 \
             (now: {})",
            version.as_deref().unwrap_or("unset")
        );
    }
}

/// Build the static library with the `blood` compiler on `PATH`.
fn build_from_source(blood_dir: &Path, target: &Target) -> PathBuf {
    assert!(
        target.os == "linux" || (target.os == "macos" && target.arch == "aarch64"),
        "`from-source` builds a static library, which Blood 0.0.23 can only do for Linux and \
         arm64 Apple targets, not {}. Set BLOODGRES_LIB_DIR instead.",
        target.triple
    );
    println!(
        "cargo:rerun-if-changed={}",
        blood_dir.join("workspace.blood").display()
    );
    watch_tree(&blood_dir.join("pkg"));

    let out_dir = PathBuf::from(env_string("OUT_DIR"));
    let mut command = Command::new("blood");
    command
        .current_dir(blood_dir)
        .args(["build", "bloodgres_cabi", "--release", "--opt", "z"])
        .args(["--emit", "staticlib", "--rt-prefix", "bloodgres", "-o"])
        .arg(out_dir.join(STATIC.file));
    if target.triple != target.host {
        command.args(["--target", &target.triple]);
    }

    let output = command.output().unwrap_or_else(|error| {
        panic!("could not run `blood` ({error}); put Blood 0.0.23 on PATH")
    });
    assert!(
        output.status.success(),
        "`blood build` failed ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    out_dir
}

fn watch_tree(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            watch_tree(&path);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("blood" | "c" | "h")
        ) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn file_names(candidates: &[Candidate]) -> String {
    let names: Vec<&str> = candidates.iter().map(|c| c.file).collect();
    names.join(" or ")
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn env_string(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Cargo did not set {name}"))
}
