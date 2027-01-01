//! Small state files the server keeps next to `db.bg` in a database directory.
//!
//! Blood knows nothing about them. Each is a regular file of mode `0600`, replaced atomically.

#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write as _};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use crate::auth::csprng_bytes;
use crate::ffi::sync_dir;
use crate::repl::generate_system_id;
use crate::rng::random_hex;
#[cfg(unix)]
use crate::shared::{O_NOFOLLOW, O_NONBLOCK};

/// Secret behind the SCRAM salts shown for unknown roles.
const SCRAM_MOCK_KEY_FILE: &str = "scram_mock.key";
/// The 64-bit cluster identifier that `IDENTIFY_SYSTEM` reports.
pub(crate) const CLUSTER_ID_FILE: &str = "cluster.id";
/// Present once the bootstrap superuser had any `rolpassword`; see [`crate::auth::seed_boot_password`].
pub(crate) const BOOT_PASSWORD_FILE: &str = "boot_password.seeded";

/// Contents of a state file, or `None` if it does not exist. Anything but a regular file is refused.
pub(crate) fn read_state_file(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let mut out = Vec::new();
    opts.open(path)?.take(max).read_to_end(&mut out)?;
    Ok(Some(out))
}

/// Atomically create or replace `<dir>/<name>` and make it durable.
pub(crate) fn write_state_file(dir: &Path, name: &str, payload: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp.{}", random_hex(8)?));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp)?;
    let written = file
        .write_all(payload)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, dir.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    sync_dir(dir)
}

/// Load or create the secret behind mock salts, so that they stay the same across restarts of a
/// disk-backed server.
pub(crate) fn load_or_create_mock_secret(dir: Option<&Path>) -> io::Result<[u8; 32]> {
    if let Some(dir) = dir
        && let Some(bytes) = read_state_file(&dir.join(SCRAM_MOCK_KEY_FILE), 32)?
        && let Ok(secret) = bytes.try_into()
    {
        return Ok(secret);
    }
    let mut secret = [0u8; 32];
    csprng_bytes(&mut secret)?;
    if let Some(dir) = dir {
        write_state_file(dir, SCRAM_MOCK_KEY_FILE, &secret)?;
    }
    Ok(secret)
}

/// The cluster identifier stored in `dir`, if there is a valid one.
pub(crate) fn read_cluster_id(dir: &Path) -> io::Result<Option<Arc<str>>> {
    let bytes = read_state_file(&dir.join(CLUSTER_ID_FILE), 64)?;
    Ok(bytes
        .and_then(|b| String::from_utf8(b).ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| t.parse::<u64>().is_ok_and(|v| v > 0))
        .map(Arc::from))
}

pub(crate) fn write_cluster_id(dir: &Path, id: &str) -> io::Result<()> {
    write_state_file(dir, CLUSTER_ID_FILE, format!("{id}\n").as_bytes())
}

/// Load or create the cluster identifier; a random one without a directory to keep it in.
pub(crate) fn load_or_create_cluster_id(dir: Option<&Path>) -> io::Result<Arc<str>> {
    let Some(dir) = dir else {
        return generate_system_id();
    };
    if let Some(id) = read_cluster_id(dir)? {
        return Ok(id);
    }
    let id = generate_system_id()?;
    write_cluster_id(dir, &id)?;
    Ok(id)
}
