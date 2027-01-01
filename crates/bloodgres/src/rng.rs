//! Operating-system CSPRNG access. There is deliberately no userspace fallback: a target without a
//! supported OS source gets an error instead of guessable tokens, salts, and nonces.

use std::io;

/// Fill `out` with cryptographically secure random bytes from the operating system.
#[cfg(unix)]
pub(crate) fn fill_random(out: &mut [u8]) -> io::Result<()> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")?.read_exact(out)
}

/// Fill `out` with cryptographically secure random bytes from the operating system.
#[cfg(windows)]
pub(crate) fn fill_random(out: &mut [u8]) -> io::Result<()> {
    /// Use the system-preferred RNG; the algorithm handle must then be null.
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            algorithm: *mut std::ffi::c_void,
            buffer: *mut u8,
            len: u32,
            flags: u32,
        ) -> i32;
    }

    for chunk in out.chunks_mut(u32::MAX as usize) {
        // SAFETY: `chunk` is valid for `chunk.len()` writable bytes, which fits in `u32`, and a
        // null algorithm handle is required with `BCRYPT_USE_SYSTEM_PREFERRED_RNG`.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(io::Error::other(format!(
                "BCryptGenRandom failed (NTSTATUS {status:#010x})"
            )));
        }
    }
    Ok(())
}

/// No supported OS entropy source on this target: fail closed.
#[cfg(not(any(unix, windows)))]
pub(crate) fn fill_random(_out: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no operating-system CSPRNG is available on this target",
    ))
}

/// `bytes` CSPRNG bytes as lowercase hex.
pub(crate) fn random_hex(bytes: usize) -> io::Result<String> {
    use std::fmt::Write as _;
    let mut random = vec![0u8; bytes];
    fill_random(&mut random)?;
    let mut hex = String::with_capacity(bytes * 2);
    for byte in &random {
        let _ = write!(hex, "{byte:02x}");
    }
    crate::auth::zeroize_bytes(&mut random);
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_is_fresh_and_full_length() {
        let a = random_hex(32).expect("random");
        let b = random_hex(32).expect("random");
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        fill_random(&mut []).expect("empty fill");
    }
}
