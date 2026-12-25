//! Checks that the native library links and answers:
//! `cargo run -p bloodgres-sys --example abi_smoke`.

use bloodgres_sys as sys;

fn main() {
    let path = b":memory:";
    let mut engine = 0u64;
    let mut session = 0u64;
    // SAFETY: the thread registers before any other call and leaves last, `path` outlives the
    // call that reads it, and both out-pointers are valid `u64`s.
    unsafe {
        assert_eq!(sys::bloodgres_thread_enter(), 0, "thread_enter");
        assert_eq!(sys::bloodgres_abi_version(), 1, "ABI version");
        let status = sys::bloodgres_engine_open(path.as_ptr(), path.len(), &mut engine);
        assert_eq!(status, sys::BLOODGRES_OK, "engine_open");
        let status = sys::bloodgres_session_open(engine, &mut session);
        assert_eq!(status, sys::BLOODGRES_OK, "session_open");
        assert_eq!(sys::bloodgres_session_close(session), sys::BLOODGRES_OK);
        assert_eq!(sys::bloodgres_engine_close(engine), sys::BLOODGRES_OK);
        sys::bloodgres_thread_leave();
    }
    println!("bloodgres ABI smoke test passed");
}
