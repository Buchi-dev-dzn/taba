//! Size-capped logs with one rotated `.1` file (issue #45).
//!
//! Service logs are rotated by **copy and truncate**, never by rename. A
//! running service writes its log through a descriptor (Unix) or handle
//! (Windows) it inherited from `taba run`, which opened the file in append
//! mode (`O_APPEND`; `FILE_APPEND_DATA` without `FILE_WRITE_DATA`). taba
//! cannot reopen that descriptor inside another process, so:
//!
//! - renaming the file would leave the service writing into `<name>.log.1`
//!   forever (Unix) and may be refused on Windows while a reader holds the
//!   file without `FILE_SHARE_DELETE`;
//! - copying the contents to `<name>.log.1` and truncating the original in
//!   place keeps the path and the file identity. Because every write of the
//!   service is an append, the kernel places its next write at the new end
//!   of file (offset 0 after the truncate) on macOS, Linux and Windows alike,
//!   so the service keeps logging without a gap or a sparse hole. Readers
//!   use the archive's identity to detect rotation even after rapid regrowth.
//!
//! Output appended between the last captured byte and the truncate can be
//! lost. In particular, delayed filesystem calls can lengthen that window.
//!
//! `events.jsonl` is opened, appended to and closed by each taba process
//! under the global lock, so it is rotated by a plain rename.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const MAX_COPY: u64 = 64 * 1024 * 1024;
pub const COPY_TIME: Duration = Duration::from_millis(250);
const BLOCK: usize = 64 * 1024;

/// `<file>.1`, the single rotated generation of `path`.
pub fn rotated(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

pub fn ordinary(m: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(unix)]
    !m.file_type().is_symlink()
}

fn file_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(m) if ordinary(&m) && m.is_file() => Ok(Some(m)),
        Ok(_) => Err(io::Error::other("not an ordinary log file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn no_follow(opts: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts
}

// Stable for the lifetime of a file. Include the archive's modification
// timestamp below to distinguish file IDs recycled between reader polls.
#[cfg(unix)]
fn file_id(_: &File, m: &Metadata) -> io::Result<((u64, u64), u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok(((m.dev(), m.ino()), m.nlink()))
}

#[cfg(windows)]
fn file_id(f: &File, _: &Metadata) -> io::Result<((u64, u64), u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `f` is live and `info` is writable for the entire call.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle().cast(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok((
        (u64::from(info.dwVolumeSerialNumber), index),
        u64::from(info.nNumberOfLinks),
    ))
}

struct Gate(File);

impl Drop for Gate {
    fn drop(&mut self) {
        // A concurrent process spawn can briefly inherit a Unix file
        // description before exec closes it. Release the lock now.
        let _ = self.0.unlock();
    }
}

// Separate from the state lock: log readers need not wait for unrelated
// state changes. Rotation holds this only across publication and truncate.
fn gate(root: &Path, shared: bool) -> io::Result<Option<Gate>> {
    let path = root.join("log-rotation.lock");
    file_metadata(&path)?;
    let f = no_follow(&mut crate::state::private_file())
        .read(true)
        .write(true)
        .open(path)?;
    let m = f.metadata()?;
    if !ordinary(&m) || !m.is_file() || file_id(&f, &m)?.1 != 1 {
        return Err(io::Error::other("not an ordinary log rotation lock"));
    }
    match if shared {
        f.try_lock_shared()
    } else {
        f.try_lock()
    } {
        Ok(()) => Ok(Some(Gate(f))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

// The state root can be selected by the user. Below it rotation operates
// only within taba's ordinary logs and scope directories.
fn check_log_parent(root: &Path, path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("log has no parent"))?;
    let logs = root.join("logs");
    if parent.parent() != Some(logs.as_path()) {
        return Err(io::Error::other("not a taba service log"));
    }
    for dir in [&logs, parent] {
        let m = dir.symlink_metadata()?;
        if !ordinary(&m) || !m.is_dir() {
            return Err(io::Error::other("not an ordinary log directory"));
        }
    }
    Ok(())
}

/// Call under the state lock. No path is modified until the complete copy
/// has been staged, and then no further copy is attempted after publication.
pub fn copy_truncate(root: &Path, path: &Path, max: u64, deadline: Instant) -> io::Result<bool> {
    copy_with_limits(root, path, max, deadline, MAX_COPY, |_, _| Ok(()))
}

fn copy_with_limits(
    root: &Path,
    path: &Path,
    max: u64,
    deadline: Instant,
    budget: u64,
    before_publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<bool> {
    match check_log_parent(root, path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    }
    if file_metadata(path)?.is_none_or(|m| m.len() <= max || m.len() > budget) {
        return Ok(false);
    }
    let mut src = no_follow(OpenOptions::new().read(true).write(true)).open(path)?;
    let m = src.metadata()?;
    if !ordinary(&m) || !m.is_file() || file_id(&src, &m)?.1 != 1 {
        return Err(io::Error::other("not an ordinary, single-link log file"));
    }
    let mut end = m.len();
    if end <= max || end > budget || Instant::now() >= deadline {
        return Ok(false);
    }
    let dest = rotated(path);
    file_metadata(&dest)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".taba-rotate-")
        .tempfile_in(path.parent().expect("validated parent"))?;
    let mut block = [0; BLOCK];
    let mut pos = 0;
    // Snapshot, then at most one exact, separately measured catch-up.
    for pass in 0..2 {
        while pos < end {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let n = (end - pos).min(BLOCK as u64) as usize;
            // Use a single bounded read (rather than retrying indefinitely).
            let got = src.read(&mut block[..n])?;
            if got == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let mut pending = &block[..got];
            while !pending.is_empty() {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                let written = tmp.write(pending)?;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                pending = &pending[written..];
            }
            pos += got as u64;
        }
        if pass == 0 {
            end = src.metadata()?.len();
            if end < pos || end > budget {
                return Ok(false);
            }
        }
    }
    tmp.flush()?;
    if Instant::now() >= deadline {
        return Ok(false);
    }
    let Some(_gate) = gate(root, false)? else {
        return Ok(false);
    };
    let current_len = src.metadata()?.len();
    // Defer instead of knowingly discarding bytes which arrived after
    // the bounded catch-up. Appends after this check can still race it.
    if current_len != pos || Instant::now() >= deadline {
        return Ok(false);
    }
    before_publish(tmp.path(), &dest)?;
    // Close the staging handle before replacement (including on Windows).
    // TempPath cleans up only this invocation's uniquely created file.
    tmp.into_temp_path().persist(&dest)?;
    src.set_len(0)?;
    Ok(true)
}

/// Renames a closed audit log under the state lock; no byte copy is needed.
pub fn rename_if_over(path: &Path, max: u64) -> io::Result<bool> {
    if file_metadata(path)?.is_none_or(|m| m.len() < max) {
        return Ok(false);
    }
    let dest = rotated(path);
    file_metadata(&dest)?;
    fs::rename(path, dest)?;
    Ok(true)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Generation((u64, u64), std::time::SystemTime);

fn generation(path: &Path) -> io::Result<Option<Generation>> {
    let name = rotated(path);
    let m = match name.symlink_metadata() {
        Ok(m) if ordinary(&m) && m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    };
    #[cfg(windows)]
    let id = {
        use std::os::windows::fs::OpenOptionsExt;
        let f = no_follow(OpenOptions::new().access_mode(0)).open(name)?;
        file_id(&f, &m)?.0
    };
    Ok(Some(Generation(id, m.modified()?)))
}

#[derive(Clone, Copy)]
pub struct Window {
    generation: Option<Generation>,
    pub end: u64,
}

pub enum Chunk {
    /// Publication in progress. Try again on the next poll.
    Busy,
    /// A finite snapshot crossed a rotation. Do not mix generations.
    Changed,
    Read,
}

pub struct LogReader {
    path: PathBuf,
    file: File,
    window: Window,
    pub pos: u64,
}

impl LogReader {
    pub fn open(root: &Path, path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut log = Self {
            path: path.into(),
            file,
            window: Window {
                generation: None,
                end: 0,
            },
            pos: 0,
        };
        log.window = log.snapshot(root)?;
        Ok(log)
    }

    fn sample(&self) -> io::Result<Window> {
        Ok(Window {
            generation: generation(&self.path)?,
            end: self.file.metadata()?.len(),
        })
    }

    pub fn snapshot(&self, root: &Path) -> io::Result<Window> {
        for _ in 0..10 {
            if let Some(_guard) = gate(root, true)? {
                return self.sample();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "log rotation in progress",
        ))
    }

    /// Scan without holding the publication guard. Confirm the same
    /// generation afterwards, retrying if rotation raced the scan.
    pub fn tail(
        &mut self,
        root: &Path,
        bytes: Option<u64>,
        lines: Option<u64>,
    ) -> io::Result<Window> {
        for _ in 0..3 {
            let window = self.snapshot(root)?;
            let min = bytes.map_or(0, |n| window.end.saturating_sub(n));
            let pos = match lines {
                Some(n) => crate::log_tail_start(&mut self.file, min, window.end, n),
                None => Ok(min),
            };
            let now = self.snapshot(root)?;
            if now.generation == window.generation && now.end >= window.end {
                self.window = window;
                self.pos = pos?;
                return Ok(window);
            }
        }
        Err(io::Error::other("log changed while finding the tail"))
    }

    /// Read one bounded chunk without holding a lock across output or UI work.
    /// With no finite window, reset even if the file has already regrown.
    pub fn read(
        &mut self,
        root: &Path,
        limit: Option<Window>,
        buf: &mut Vec<u8>,
    ) -> io::Result<Chunk> {
        buf.clear();
        let Some(_guard) = gate(root, true)? else {
            return Ok(Chunk::Busy);
        };
        let now = self.sample()?;
        let end = if let Some(window) = limit {
            if now.generation != window.generation || now.end < window.end {
                return Ok(Chunk::Changed);
            }
            window.end
        } else {
            if (now.generation.is_some() && now.generation != self.window.generation)
                || now.end < self.pos
            {
                self.pos = 0;
            }
            now.end
        };
        let len = end.saturating_sub(self.pos).min(BLOCK as u64);
        if len != 0 {
            self.file.seek(SeekFrom::Start(self.pos))?;
            (&mut self.file).take(len).read_to_end(buf)?;
            self.pos += buf.len() as u64;
        }
        self.window = now;
        Ok(Chunk::Read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("logs").join("test").join("web.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        (d, path)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn rotate(root: &Path, log: &Path, max: u64) -> bool {
        copy_with_limits(root, log, max, deadline(), MAX_COPY, |_, _| Ok(())).unwrap()
    }

    #[test]
    fn copy_truncate_keeps_an_open_append_handle_writing_at_the_start() {
        let (d, log) = setup();
        // The service's handle, opened like `taba run` opens it.
        let mut child = crate::state::private_file()
            .append(true)
            .open(&log)
            .unwrap();
        child.write_all(&[b'a'; 100]).unwrap();
        assert!(!rotate(d.path(), &log, 100), "not over the cap");
        child.write_all(b"\n").unwrap();
        assert!(rotate(d.path(), &log, 100));
        let mut old = vec![b'a'; 100];
        old.push(b'\n');
        assert_eq!(fs::read(rotated(&log)).unwrap(), old);
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        child.write_all(b"after\n").unwrap();
        // No hole of zeros: the append lands at the new end of file.
        assert_eq!(fs::read(&log).unwrap(), b"after\n");
        assert_eq!(fs::read_dir(log.parent().unwrap()).unwrap().count(), 2);

        // A second rotation replaces the `.1` file.
        child.write_all(&[b'b'; 200]).unwrap();
        assert!(rotate(d.path(), &log, 100));
        assert!(fs::read(rotated(&log)).unwrap().starts_with(b"after\nbbb"));
    }

    #[test]
    fn missing_files_are_not_rotated() {
        let (d, log) = setup();
        assert!(!rotate(d.path(), &log, 0));
        assert!(!rename_if_over(&d.path().join("events.jsonl"), 1).unwrap());
    }

    #[test]
    fn rename_rotates_at_the_cap() {
        let d = tempfile::tempdir().unwrap();
        let ev = d.path().join("events.jsonl");
        fs::write(&ev, "x\n").unwrap();
        assert!(!rename_if_over(&ev, 3).unwrap());
        assert!(rename_if_over(&ev, 2).unwrap());
        assert!(!ev.exists());
        assert_eq!(fs::read_to_string(rotated(&ev)).unwrap(), "x\n");
    }

    #[test]
    fn over_copy_limit_preserves_current_and_prior_logs() {
        let (d, log) = setup();
        let prior = rotated(&log);
        let mut live = File::create(&log).unwrap();
        live.write_all(b"current\n").unwrap();
        live.set_len(MAX_COPY + 1).unwrap();
        drop(live);
        fs::write(&prior, b"prior\n").unwrap();

        assert!(!copy_truncate(d.path(), &log, MAX_COPY - 1, deadline()).unwrap());
        let mut live = File::open(&log).unwrap();
        assert_eq!(live.metadata().unwrap().len(), MAX_COPY + 1);
        let mut prefix = [0; 8];
        live.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"current\n");
        assert_eq!(fs::read(&prior).unwrap(), b"prior\n");
        assert_eq!(fs::read_dir(log.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn budget_and_prepublication_io_failure_preserve_both_logs() {
        let (d, log) = setup();
        let prior = rotated(&log);
        fs::write(&log, b"current\n").unwrap();
        fs::write(&prior, b"prior\n").unwrap();
        assert!(
            !copy_with_limits(d.path(), &log, 1, deadline(), 4, |_, _| panic!(
                "over budget"
            ))
            .unwrap()
        );
        assert!(
            !copy_with_limits(d.path(), &log, 1, Instant::now(), MAX_COPY, |_, _| panic!(
                "over time"
            ))
            .unwrap()
        );
        let guard = gate(d.path(), true).unwrap().unwrap();
        assert!(!rotate(d.path(), &log, 1));
        drop(guard);
        let failure = copy_with_limits(d.path(), &log, 1, deadline(), MAX_COPY, |staged, _| {
            assert_eq!(fs::read(staged)?, b"current\n");
            Err(io::Error::other("injected I/O failure"))
        });
        assert_eq!(failure.unwrap_err().to_string(), "injected I/O failure");
        assert_eq!(fs::read(&log).unwrap(), b"current\n");
        assert_eq!(fs::read(&prior).unwrap(), b"prior\n");
        assert_eq!(fs::read_dir(log.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn reader_does_not_mix_generations_even_after_regrowth() {
        let (d, log) = setup();
        fs::write(&log, b"old\n").unwrap();
        let mut reader = LogReader::open(d.path(), &log).unwrap();
        let window = reader.tail(d.path(), None, Some(1)).unwrap();
        let mut buf = Vec::new();
        assert!(matches!(
            reader.read(d.path(), Some(window), &mut buf).unwrap(),
            Chunk::Read
        ));
        assert_eq!(buf, b"old\n");
        for new in [b"first generation\n".as_slice(), b"second generation\n"] {
            assert!(rotate(d.path(), &log, 1));
            fs::write(&log, new).unwrap();
            assert!(matches!(
                reader.read(d.path(), Some(window), &mut buf).unwrap(),
                Chunk::Changed
            ));
            assert!(buf.is_empty());
            assert!(matches!(
                reader.read(d.path(), None, &mut buf).unwrap(),
                Chunk::Read
            ));
            assert_eq!(buf, new);
        }
    }
}
