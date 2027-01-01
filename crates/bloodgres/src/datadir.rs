//! Small state files the server keeps next to `db.bg` in a database directory.
//!
//! Blood knows nothing about them. Each is a regular file of mode `0600`, replaced atomically.

#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write as _};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::auth::csprng_bytes;
use crate::ffi::sync_dir;
use crate::repl::{format_lsn, generate_system_id, parse_lsn_strict};
use crate::rng::random_hex;
#[cfg(unix)]
use crate::shared::{O_NOFOLLOW, O_NONBLOCK};

/// Secret behind the SCRAM salts shown for unknown roles.
const SCRAM_MOCK_KEY_FILE: &str = "scram_mock.key";
/// The 64-bit cluster identifier that `IDENTIFY_SYSTEM` reports.
pub(crate) const CLUSTER_ID_FILE: &str = "cluster.id";
/// Present once the bootstrap superuser had any `rolpassword`; see [`crate::auth::seed_boot_password`].
pub(crate) const BOOT_PASSWORD_FILE: &str = "boot_password.seeded";

/// Present in the directory of a standby, which must not be opened as a primary by accident. Names
/// the primary it follows; see [`Upstream`].
pub(crate) const STANDBY_FILE: &str = "standby.signal";
/// Where each earlier timeline of this database ended.
const HISTORY_FILE: &str = "timeline.history";
/// Names this directory in the claims of a WAL archive. Not the cluster identifier, which a promoted
/// standby shares with its former primary.
const ARCHIVE_ID_FILE: &str = "archive.id";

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

fn read_id(dir: &Path, name: &str) -> io::Result<Option<Arc<str>>> {
    let bytes = read_state_file(&dir.join(name), 64)?;
    Ok(bytes
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| parse_id(t.trim())))
}

fn parse_id(text: &str) -> Option<Arc<str>> {
    text.parse::<u64>().is_ok_and(|v| v > 0).then(|| text.into())
}

fn load_or_create_id(dir: &Path, name: &str) -> io::Result<Arc<str>> {
    if let Some(id) = read_id(dir, name)? {
        return Ok(id);
    }
    let id = generate_system_id()?;
    write_state_file(dir, name, format!("{id}\n").as_bytes())?;
    Ok(id)
}

/// The cluster identifier stored in `dir`, if there is a valid one.
pub(crate) fn read_cluster_id(dir: &Path) -> io::Result<Option<Arc<str>>> {
    read_id(dir, CLUSTER_ID_FILE)
}

pub(crate) fn write_cluster_id(dir: &Path, id: &str) -> io::Result<()> {
    write_state_file(dir, CLUSTER_ID_FILE, format!("{id}\n").as_bytes())
}

pub(crate) fn load_or_create_cluster_id(dir: &Path) -> io::Result<Arc<str>> {
    load_or_create_id(dir, CLUSTER_ID_FILE)
}

pub(crate) fn load_or_create_archive_id(dir: &Path) -> io::Result<Arc<str>> {
    load_or_create_id(dir, ARCHIVE_ID_FILE)
}

// ---------------------------------------------------------------------------
// Standbys and timelines
// ---------------------------------------------------------------------------

/// The primary a standby follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Upstream {
    pub(crate) system_id: Arc<str>,
    pub(crate) timeline: u32,
}

/// What `dir` says about being a standby: `None` if it is not one, `Some(None)` if it does not say of
/// which primary.
pub(crate) fn read_standby_marker(dir: &Path) -> io::Result<Option<Option<Upstream>>> {
    let Some(bytes) = read_state_file(&dir.join(STANDBY_FILE), 1024)? else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&bytes);
    let field = |name: &str| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
    };
    Ok(Some((|| {
        Some(Upstream {
            system_id: parse_id(field("system_id")?)?,
            timeline: field("timeline")?.parse().ok().filter(|tl| *tl > 0)?,
        })
    })()))
}

pub(crate) fn write_standby_marker(dir: &Path, upstream: &Upstream) -> io::Result<()> {
    let Upstream { system_id, timeline } = upstream;
    let text = format!("system_id = {system_id}\ntimeline = {timeline}\n");
    write_state_file(dir, STANDBY_FILE, text.as_bytes())
}

pub(crate) fn remove_standby_marker(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(STANDBY_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => sync_dir(dir),
    }
}

/// Timelines and the LSN at which each was left for the next one, in order.
pub(crate) type History = Vec<(u32, u64)>;

/// Parse PostgreSQL's timeline history format, `<timeline> <switch LSN> <reason>` on each line.
/// Leaves out a switch at 0/0, which stands for an unknown one.
pub(crate) fn parse_history(text: &str) -> History {
    let mut history: History = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let timeline = fields.next()?.parse().ok()?;
            let lsn = parse_lsn_strict(fields.next()?)?;
            (timeline > 0 && lsn > 0).then_some((timeline, lsn))
        })
        .collect();
    history.sort_unstable();
    history.dedup_by_key(|(timeline, _)| *timeline);
    history
}

pub(crate) fn read_history(dir: &Path) -> io::Result<History> {
    let bytes = read_state_file(&dir.join(HISTORY_FILE), 1024 * 1024)?;
    Ok(bytes.map_or_else(Vec::new, |b| parse_history(&String::from_utf8_lossy(&b))))
}

pub(crate) fn write_history(dir: &Path, history: &History) -> io::Result<()> {
    let text: String = history
        .iter()
        .map(|(timeline, lsn)| format!("{timeline}\t{}\tpromoted\n", format_lsn(*lsn)))
        .collect();
    write_state_file(dir, HISTORY_FILE, text.as_bytes())
}

// ---------------------------------------------------------------------------
// Replacing a database
// ---------------------------------------------------------------------------

/// The engine's files. `db.bg` comes last: it is what makes a directory a database.
const ENGINE_FILES: [&str; 4] = ["toast.bg", "pages.bg", "wal.bg", "db.bg"];

/// Files of the server that describe the database in a directory rather than the directory: a
/// database that takes its place is another cluster, with other passwords, and nobody's standby.
const SERVER_FILES: [&str; 6] = [
    "endpoint.meta",
    CLUSTER_ID_FILE,
    ARCHIVE_ID_FILE,
    BOOT_PASSWORD_FILE,
    HISTORY_FILE,
    STANDBY_FILE,
];

/// Put the engine files of the directory `stage` in place of the database in `dir`, and remove
/// everything else that belonged to that, so that none of its data stays behind. The caller holds
/// the owner lock of `dir`. Both directories are on the same file system.
///
/// On an error the old database is still there, unless only its removal failed, which the error
/// says.
pub(crate) fn replace_database(stage: &Path, dir: &Path) -> io::Result<()> {
    replace_database_with(stage, dir, |from, to| fs::rename(from, to))
}

/// `install_db` renames the new `db.bg` into place.
pub(crate) fn replace_database_with(
    stage: &Path,
    dir: &Path,
    install_db: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Look at everything before touching anything.
    let mut old = Vec::new();
    for name in ENGINE_FILES.into_iter().chain(SERVER_FILES) {
        for name in [name.to_owned(), format!("{name}.tmp")] {
            match fs::symlink_metadata(dir.join(&name)) {
                Ok(meta) if meta.is_dir() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is a directory", dir.join(&name).display()),
                    ));
                }
                Ok(_) => old.push(name),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }

    // `db.bg` is replaced in one step. The others are moved aside before, so that a crash never
    // leaves the new `db.bg` next to the `wal.bg` of the old one.
    let suffix = format!("restore-bak-{}", random_hex(8)?);
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut installed: Vec<PathBuf> = Vec::new();
    let result = (|| {
        for name in old.iter().filter(|name| *name != "db.bg") {
            let (path, backup) = (dir.join(name), dir.join(format!("{name}.{suffix}")));
            fs::rename(&path, &backup)?;
            moved.push((backup, path));
        }
        for name in ENGINE_FILES.into_iter().filter(|name| *name != "db.bg") {
            let to = dir.join(name);
            match fs::rename(stage.join(name), &to) {
                Ok(()) => installed.push(to),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        sync_dir(dir)?;
        install_db(&stage.join("db.bg"), &dir.join("db.bg"))
    })();
    if let Err(e) = result {
        for path in installed {
            let _ = fs::remove_file(path);
        }
        for (backup, path) in moved {
            let _ = fs::rename(backup, path);
        }
        let _ = sync_dir(dir);
        return Err(e);
    }
    sync_dir(dir)?;

    let mut failed = None;
    for (backup, _) in moved {
        if let Err(e) = fs::remove_file(&backup) {
            failed = Some(io::Error::new(
                e.kind(),
                format!(
                    "the database was replaced, but {} with data of the old one could not be removed: {e}",
                    backup.display()
                ),
            ));
        }
    }
    sync_dir(dir)?;
    failed.map_or(Ok(()), Err)
}

/// A private directory that is removed on drop, with what is in it.
pub(crate) struct StageDir(PathBuf);

impl StageDir {
    /// Name of a stage that does not exist yet, in `parent`.
    pub(crate) fn reserve(parent: &Path) -> io::Result<Self> {
        Ok(Self(parent.join(format!(
            "{STAGE_PREFIX}{}-{}",
            std::process::id(),
            random_hex(8)?
        ))))
    }

    pub(crate) fn create(parent: &Path) -> io::Result<Self> {
        let stage = Self::reserve(parent)?;
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
        };
        builder.create(&stage.0)?;
        Ok(stage)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const STAGE_PREFIX: &str = ".bg-restore-";

/// Whether `dir` holds anything but an owner lock and the remains of an interrupted restore.
pub(crate) fn is_occupied(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != "owner.lock" && !name.to_string_lossy().starts_with(STAGE_PREFIX) {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Timelines in a WAL archive
// ---------------------------------------------------------------------------

/// Archived segments are named after their timeline and LSNs, but two clusters restored from the same
/// backup get the same timeline and may write different WAL at the same LSNs, and the engine replaces
/// an archived segment of the same name. So each timeline in an archive belongs to the one database
/// named in its claim, `<timeline>.owner`, and nobody else archives under it.
fn claim_path(archive: &Path, timeline: u32) -> PathBuf {
    archive.join(format!("{timeline:08X}.owner"))
}

/// Take `timeline` of `archive` for the database `owner_id`, whose WAL ends at `lsn`, if known. Fails
/// with [`io::ErrorKind::AlreadyExists`] if it is another's.
pub(crate) fn claim_timeline(
    archive: &Path,
    timeline: u32,
    owner_id: &str,
    lsn: Option<u64>,
) -> io::Result<()> {
    let taken = |by: String| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "timeline {timeline} in the WAL archive {} belongs to {by}, whose WAL would be overwritten; \
                 use another archive directory, or restore with --wal-archive to get a timeline of your own",
                archive.display()
            ),
        )
    };
    // Every frame was in our WAL before it was archived, so what lies beyond it is not ours. This
    // also tells a copy of a database directory, which has the same identifier, and archives
    // from before there were claims.
    if let Some(lsn) = lsn
        && let Some(last) = archived_segments(archive)?
            .filter(|(tl, _)| *tl == timeline)
            .map(|(_, last)| last)
            .max()
        && last > lsn
    {
        return Err(taken(format!(
            "a database that has written more WAL (up to {}) than this one (up to {})",
            format_lsn(last),
            format_lsn(lsn)
        )));
    }

    let path = claim_path(archive, timeline);
    for _ in 0..2 {
        let claimed = read_state_file(&path, 64)?;
        match claimed.as_deref().map(<[u8]>::trim_ascii) {
            Some(owner) if owner == owner_id.as_bytes() => return Ok(()),
            // Left by a crash while it was written.
            Some(b"") => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                return write_state_file(archive, &name, format!("{owner_id}\n").as_bytes());
            }
            Some(owner) => {
                let owner = String::from_utf8_lossy(owner);
                return Err(taken(format!("the database {owner} (this is {owner_id})")));
            }
            None => {}
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&path) {
            Ok(mut file) => {
                file.write_all(format!("{owner_id}\n").as_bytes())?;
                file.sync_all()?;
                return sync_dir(archive);
            }
            // Somebody else was faster: see who.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(taken("another database".to_owned()))
}

/// The highest timeline that is in use in `archive`, or 0.
pub(crate) fn newest_timeline(archive: &Path) -> io::Result<u32> {
    let mut newest = archived_segments(archive)?.map(|(tl, _)| tl).max().unwrap_or(0);
    for entry in fs::read_dir(archive)? {
        let name = entry?.file_name();
        if let Some(tl) = name.to_str().and_then(|n| n.strip_suffix(".owner"))
            && tl.len() == 8
            && let Ok(tl) = u32::from_str_radix(tl, 16)
        {
            newest = newest.max(tl);
        }
    }
    Ok(newest)
}

/// Timeline and last LSN of every `<timeline>-<first>-<last>.bgwal` in `archive`.
fn archived_segments(archive: &Path) -> io::Result<impl Iterator<Item = (u32, u64)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(archive)? {
        let name = entry?.file_name();
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".bgwal")) else {
            continue;
        };
        let mut parts = stem.split('-');
        if let (Some(tl), Some(_), Some(last), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let (Ok(tl), Ok(last)) = (u32::from_str_radix(tl, 16), u64::from_str_radix(last, 16))
        {
            out.push((tl, last));
        }
    }
    Ok(out.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("bg-datadir-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut out: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().unwrap().is_file())
            .map(|e| {
                let text = fs::read_to_string(e.path()).unwrap();
                (e.file_name().into_string().unwrap(), text)
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn replacing_a_database_is_all_or_nothing() {
        let scratch = Scratch::new("replace");
        let dir = scratch.0.as_path();
        for name in ENGINE_FILES.into_iter().chain(SERVER_FILES) {
            fs::write(dir.join(name), "old").unwrap();
            fs::write(dir.join(format!("{name}.tmp")), "old tmp").unwrap();
        }
        fs::write(dir.join(SCRAM_MOCK_KEY_FILE), "key").unwrap();
        fs::write(dir.join("owner.lock"), "").unwrap();
        let before = files(dir);

        let stage = StageDir::create(dir).unwrap();
        fs::write(stage.path().join("db.bg"), "new").unwrap();
        fs::write(stage.path().join("toast.bg"), "new").unwrap();
        let err = replace_database_with(stage.path(), dir, |_, _| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(files(dir), before);

        fs::write(stage.path().join("toast.bg"), "new").unwrap();
        replace_database(stage.path(), dir).unwrap();
        drop(stage);
        let pair = |name: &str, text: &str| (name.to_owned(), text.to_owned());
        assert_eq!(
            files(dir),
            [
                pair("db.bg", "new"),
                pair("owner.lock", ""),
                pair(SCRAM_MOCK_KEY_FILE, "key"),
                pair("toast.bg", "new"),
            ]
        );
        assert!(is_occupied(dir).unwrap());

        // A directory in the way is found out before anything is moved.
        fs::create_dir(dir.join("pages.bg")).unwrap();
        let before = files(dir);
        let stage = StageDir::create(dir).unwrap();
        fs::write(stage.path().join("db.bg"), "newer").unwrap();
        assert!(replace_database(stage.path(), dir).is_err());
        assert_eq!(files(dir), before);
    }

    #[test]
    fn a_timeline_in_an_archive_has_one_owner() {
        let scratch = Scratch::new("claims");
        let dir = scratch.0.as_path();
        let refused = |tl, id: &str, lsn| {
            let err = claim_timeline(dir, tl, id, lsn).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        };
        assert_eq!(newest_timeline(dir).unwrap(), 0);
        claim_timeline(dir, 1, "11", Some(100)).unwrap();
        claim_timeline(dir, 1, "11", Some(100)).unwrap();
        refused(1, "22", Some(100));
        claim_timeline(dir, 2, "22", None).unwrap();
        assert_eq!(newest_timeline(dir).unwrap(), 2);

        // Segments without a claim: adopted by the database they can come from.
        let segment = |tl: u32, last: u64| format!("{tl:08X}-{:016X}-{last:016X}.bgwal", 1);
        fs::write(dir.join(segment(7, 500)), "").unwrap();
        assert_eq!(newest_timeline(dir).unwrap(), 7);
        refused(7, "33", Some(499));
        claim_timeline(dir, 7, "33", Some(500)).unwrap();
        // A copy of the directory of cluster 33 that fell behind.
        refused(7, "33", Some(400));

        fs::write(claim_path(dir, 9), "").unwrap();
        claim_timeline(dir, 9, "44", None).unwrap();
        refused(9, "55", None);
    }
}
