//! Raw FFI declarations matching `blood/target/include/bloodgres.h`.
//!
//! The native library is not part of this crate. The build script finds it through
//! `BLOODGRES_LIB_DIR`, a prebuilt platform package, a repository checkout or the `from-source`
//! feature, in that order, and links nothing when `DOCS_RS` is set. See `docs/PACKAGING.md`.

#![allow(non_camel_case_types)]

// Ensure Cargo sees the target-specific prebuilt metadata crates as used (they provide
// DEP_BLOODGRES_PREBUILT_<TARGET>_LIB_DIR to build.rs rather than Rust symbols).
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
extern crate bloodgres_lib_x86_64_unknown_linux_gnu as _;
#[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "gnu"))]
extern crate bloodgres_lib_aarch64_unknown_linux_gnu as _;
#[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "musl"))]
extern crate bloodgres_lib_aarch64_unknown_linux_musl as _;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
extern crate bloodgres_lib_aarch64_apple_darwin as _;
#[cfg(all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"))]
extern crate bloodgres_lib_x86_64_pc_windows_msvc as _;

use std::ffi::c_char;

/// Zero is ALWAYS reserved for Blood runtime traps on native `staticlib`/`cdylib` entries.
pub const BLOODGRES_TRAP: i32 = 0;
pub const BLOODGRES_OK: i32 = 1;
pub const BLOODGRES_NEED_MORE: i32 = 2;
pub const BLOODGRES_BUF_SMALL: i32 = 3;
pub const BLOODGRES_WOULD_BLOCK: i32 = 4;
pub const BLOODGRES_TERMINATED: i32 = 5;
pub const BLOODGRES_ERR_INVALID: i32 = -1;
pub const BLOODGRES_ERR_NOT_FOUND: i32 = -2;

unsafe extern "C" {
    pub fn bloodgres_abi_version() -> u32;

    pub fn bloodgres_engine_open(path_ptr: *const u8, path_len: usize, out_engine: *mut u64) -> i32;
    pub fn bloodgres_engine_close(engine: u64) -> i32;
    pub fn bloodgres_engine_snapshot(engine: u64, out_snap: *mut u64) -> i32;
    pub fn bloodgres_engine_branch(engine: u64, snap_id: u64, out_engine: *mut u64) -> i32;
    pub fn bloodgres_engine_checkpoint(engine: u64) -> i32;
    pub fn bloodgres_engine_wal_bytes(engine: u64) -> u64;
    pub fn bloodgres_engine_dump_image(
        engine: u64,
        out_ptr: *mut u8,
        out_len: usize,
        needed: *mut u64,
    ) -> i32;
    pub fn bloodgres_engine_load_image(
        image_ptr: *const u8,
        image_len: usize,
        out_engine: *mut u64,
    ) -> i32;
    pub fn bloodgres_engine_cancel_query(engine: u64, pid: i32, secret_key: i32) -> i32;
    pub fn bloodgres_engine_cancel_all(engine: u64) -> i32;

    // Phase 13A: Continuous WAL archiving, PITR, physical/logical streaming replication
    pub fn bloodgres_engine_set_archive_dir(
        eng: u64,
        path_ptr: *const u8,
        path_len: usize,
    ) -> i32;
    pub fn bloodgres_engine_set_standby(eng: u64, on: i32) -> i32;
    pub fn bloodgres_engine_wal_read_since(
        eng: u64,
        from_lsn: u64,
        out_ptr: *mut u8,
        out_len: usize,
        needed: *mut u64,
    ) -> i32;
    pub fn bloodgres_engine_apply_wal(
        eng: u64,
        data_ptr: *const u8,
        data_len: usize,
        out_lsn: *mut u64,
    ) -> i32;
    pub fn bloodgres_engine_restore_pitr(
        img_ptr: *const u8,
        img_len: usize,
        archive_ptr: *const u8,
        archive_len: usize,
        target_dir_ptr: *const u8,
        target_dir_len: usize,
        target_kind: i32,
        target_val: i64,
        inclusive: i32,
        out_lsn: *mut u64,
    ) -> i32;

    pub fn bloodgres_session_open(engine: u64, out_session: *mut u64) -> i32;
    pub fn bloodgres_session_feed(
        session: u64,
        input_ptr: *const u8,
        input_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
        needed: *mut u64,
    ) -> i32;
    pub fn bloodgres_session_close(session: u64) -> i32;

    pub fn bloodgres_test_trap(trigger: i32) -> i32;

    // Prefixed Blood embedding runtime hooks (`--rt-prefix bloodgres`)
    pub fn bloodgres_thread_enter() -> i32;
    pub fn bloodgres_thread_leave();
    pub fn bloodgres_last_trap_code() -> i32;
    pub fn bloodgres_last_trap_msg() -> *const c_char;
    pub fn bloodgres_cdylib_last_trap() -> i32;
}
