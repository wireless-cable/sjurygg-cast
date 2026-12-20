//! The calls that differ between Unix and Windows. The Windows calls with `unsafe` are in `sjurygg-win`.

use std::fs::File;
use std::path::{Path, PathBuf};

/// Opens `path` to read, and refuses a link as the last part. On Unix: `O_NOFOLLOW`, and `O_NONBLOCK` keeps a FIFO
/// from blocking the open. `O_NONBLOCK` has no effect on reads of a regular file (open(2)), so it stays set:
/// `unsafe_code = "forbid"` rules out fcntl. On Windows: [`sjurygg_win::open_checked`]; other programs can still
/// write, replace and delete the file (the playlist of ffmpeg, which ffmpeg replaces at each segment).
pub fn open_nofollow(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(unix)]
    return std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    #[cfg(windows)]
    return sjurygg_win::open_checked(path, false);
}

/// [`open_nofollow`] for a queue item, and for an HLS segment until the server has opened it again. On Windows, while
/// the daemon has the file open, other programs can only read it: nobody can change, rename or delete it (B2, B5).
/// Unix has no such lock: the checks are on the open descriptor.
pub fn open_item(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    return open_nofollow(path);
    #[cfg(windows)]
    return sjurygg_win::open_checked(path, true);
}

/// The standard input of one tool run on the open `file`, from its start. Unix: `try_clone`; the tool opens
/// `/proc/self/fd/0` again, with its own offset. Windows: [`sjurygg_win::reopen`], because ffmpeg reads the handle
/// itself and a clone shares the offset (a second run would start where the first stopped).
pub fn tool_input(file: &File) -> std::io::Result<File> {
    #[cfg(unix)]
    return file.try_clone();
    #[cfg(windows)]
    return sjurygg_win::reopen(file);
}

/// A path that opens the open `file` again. Unix: `/proc/self/fd/<n>`. Windows: the path of the open handle
/// (`\\?\C:\…`). The path names the same file only while the daemon holds the lock of [`open_item`]: with a handle of
/// [`open_nofollow`], another program can rename the file and put another one at the path.
pub fn fd_path(file: &File) -> Option<PathBuf> {
    #[cfg(unix)]
    return Some(PathBuf::from(format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(file)
    )));
    #[cfg(windows)]
    return sjurygg_win::final_path(file).ok();
}

/// The path of the open `file`, with all links resolved: the kernel's name of it.
pub fn real_path(file: &File) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    return std::fs::read_link(fd_path(file).unwrap_or_default());
    #[cfg(windows)]
    return sjurygg_win::final_path(file);
}

/// Reads at `offset` without a move of the file offset (`pread`). ffmpeg reads the same file as stdin from the offset.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, offset);
    // `seek_read` moves the file offset: back to where it was.
    #[cfg(windows)]
    {
        use std::io::{Seek, SeekFrom};
        let mut f = file;
        let was = f.stream_position()?;
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset);
        f.seek(SeekFrom::Start(was))?;
        n
    }
}

/// Windows (ARCHITECTURE.md §8.2): the log file of the daemon, `sjuryggd.log`. At [`LogFile::MAX`] bytes it becomes
/// `sjuryggd.old.log` (an older one is replaced), and a new file starts. So the log of one daemon takes about twice
/// `MAX`. When the rename fails (another program has the old file open), the log goes on in the same file, and the
/// next try is after `MAX` more bytes.
#[cfg(any(windows, test))]
pub struct LogFile {
    path: PathBuf,
    file: Option<File>,
    size: u64,
}

#[cfg(any(windows, test))]
impl LogFile {
    pub const MAX: u64 = 1 << 20;

    /// Opens `dir/sjuryggd.log` to append. Makes `dir`.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("sjuryggd.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file: Some(file),
            size,
        })
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        // Closed first, so that the open after the rename is of the new file. (std opens with FILE_SHARE_DELETE, so a
        // rename of the open file works too: test `std_open_allows_rename`.)
        self.file = None;
        let old = self.path.with_extension("old.log");
        let moved = std::fs::rename(&self.path, &old).or_else(|_| {
            // The old file can be in use (an editor, an antivirus scan): remove it, then try once more.
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&self.path, &old)
        });
        let dir = self.path.parent().unwrap_or(Path::new(".")).to_path_buf();
        *self = Self::open(&dir)?;
        if let Err(e) = moved {
            // The log goes on in this file; the next try is after `MAX` more bytes.
            eprintln!("sjuryggd: the log file does not rotate: {e}");
            self.size = 0;
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
impl std::io::Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.size > 0 && self.size + buf.len() as u64 > Self::MAX {
            self.rotate()?;
        }
        let n = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("no log file"))?
            .write(buf)?;
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), std::io::Write::flush)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The log rotates at `MAX`: one old file, and the total stays under twice `MAX`.
    #[test]
    fn log_file_rotates_once() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut log = LogFile::open(dir.path())?;
        let line = [b'x'; 1000];
        for _ in 0..3000 {
            log.write_all(&line)?;
        }
        let new = std::fs::metadata(dir.path().join("sjuryggd.log"))?.len();
        let old = std::fs::metadata(dir.path().join("sjuryggd.old.log"))?.len();
        assert!(new <= LogFile::MAX && old <= LogFile::MAX, "{new} {old}");
        assert!(old > LogFile::MAX - 1000, "the old file is full: {old}");
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);
        // A new open appends to the file that is there.
        drop(log);
        LogFile::open(dir.path())?.write_all(b"y")?;
        assert_eq!(
            std::fs::metadata(dir.path().join("sjuryggd.log"))?.len(),
            new + 1
        );
        Ok(())
    }

    /// A failed rotate does not stop the log: with a folder in place of the old file (rename and remove fail), the
    /// lines go on in the same file.
    #[test]
    fn log_file_goes_on_when_rotate_fails() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("sjuryggd.old.log").join("x"))?;
        let mut log = LogFile::open(dir.path())?;
        let line = [b'x'; 1000];
        for _ in 0..1500 {
            log.write_all(&line)?;
        }
        let len = std::fs::metadata(dir.path().join("sjuryggd.log"))?.len();
        assert_eq!(len, 1500 * 1000, "all lines are in the file");
        assert!(dir.path().join("sjuryggd.old.log").is_dir());
        Ok(())
    }

    /// The comment in `LogFile::rotate`: a file that std has open can be renamed (std's share mode has
    /// FILE_SHARE_DELETE).
    #[cfg(windows)]
    #[test]
    fn std_open_allows_rename() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a");
        let held = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&a)?;
        std::fs::rename(&a, dir.path().join("b"))?;
        drop(held);
        Ok(())
    }
}
