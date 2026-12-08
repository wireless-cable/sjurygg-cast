//! The Windows calls that need `unsafe`: the user SID, the named pipe with an access list for that
//! SID, the SID of the process at the other end of a pipe, the path of an open file, the job objects and the
//! launcher of the tool sandbox (`sandbox`). Empty on other systems.
#![cfg(windows)]

pub mod sandbox;

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFinalPathNameByHandleW, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// `CreateProcess` flags for a daemon that a client starts: no console, and Ctrl+C in the console of the client
/// does not reach it.
pub const DAEMON_CREATION_FLAGS: u32 = windows_sys::Win32::System::Threading::DETACHED_PROCESS
    | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
/// The error of an open when all instances of the pipe are busy.
pub const ERROR_PIPE_BUSY: i32 = windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32;

/// The name of the daemon pipe of the user `sid`.
pub fn pipe_name(sid: &str) -> OsString {
    format!(r"\\.\pipe\io.github.wireless_cable.Sjurygg-{sid}").into()
}

/// Opens the client end of the pipe `name`. The server can identify the client, but cannot act as the client.
pub fn open_pipe(name: &OsStr) -> io::Result<NamedPipeClient> {
    ClientOptions::new()
        .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
        .open(name)
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// A handle that this crate opened. Closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful open call of this crate and nothing closed it.
        unsafe { CloseHandle(self.0) };
    }
}

/// The user SID of the token of `process`, as `S-1-…`.
fn process_sid(process: HANDLE) -> io::Result<String> {
    let mut token = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Owned(token);
    // TOKEN_USER and its SID: SECURITY_MAX_SID_SIZE is 68 bytes. u64 gives the alignment of TOKEN_USER.
    let mut buf = [0u64; 32];
    let mut len = 0;
    // SAFETY: the buffer is writable for the size that we give; `len` is a valid out pointer.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start of the aligned buffer.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    // SAFETY: the SID points into `buf`, which lives during the call.
    unsafe { sid_text(user.User.Sid) }
}

/// The SID `sid` as `S-1-…`.
///
/// # Safety
/// `sid` points to a valid SID.
unsafe fn sid_text(sid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    let mut text = std::ptr::null_mut();
    // SAFETY: `sid` is valid (the caller's contract); `text` is a valid out pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ConvertSidToStringSidW gives a NUL-terminated string that LocalFree releases.
    let s = unsafe {
        let n = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        s
    };
    Ok(s)
}

/// The SID of the user of this process.
pub fn user_sid() -> io::Result<String> {
    // SAFETY: GetCurrentProcess has no preconditions; its pseudo handle needs no close.
    process_sid(unsafe { GetCurrentProcess() })
}

/// The user SID of the process `pid`.
fn pid_sid(pid: u32) -> io::Result<String> {
    // SAFETY: OpenProcess has no memory preconditions; a null result is an error.
    let p = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if p.is_null() {
        return Err(io::Error::last_os_error());
    }
    let p = Owned(p);
    process_sid(p.0)
}

/// Makes an instance of the pipe `name` that only `sid` can open, and only from this computer. `first`: the call
/// fails when the pipe exists already (`FILE_FLAG_FIRST_PIPE_INSTANCE`), so a second server or a squatter is seen.
pub fn pipe_server(name: &OsStr, sid: &str, first: bool) -> io::Result<NamedPipeServer> {
    if !sid.starts_with("S-")
        || !sid
            .bytes()
            .all(|b| b == b'S' || b == b'-' || b.is_ascii_digit())
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a SID"));
    }
    // Owner `sid` (O:), so that `server_sid` sees it also when the token gives another default owner (an elevated
    // token: Administrators). Protected (P): no inherited entry. One entry: generic all for the SID.
    let sddl = wide(OsStr::new(&format!("O:{sid}D:P(A;;GA;;;{sid})")));
    let mut sd = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `sd` is a valid out pointer; the size pointer may be null.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    // SAFETY: `sa` and the descriptor stay valid during the call; LocalFree releases the descriptor after it.
    unsafe {
        let r = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut sa).cast());
        LocalFree(sd);
        r
    }
}

/// The user SID of the server of a pipe that this client opened (B6). Two checks must agree: the user of the
/// server process, and the owner of the pipe object. The server PID stays when the server that made the instance
/// ends while another process holds the handle, and a new process can get that PID. The owner is set when the
/// instance is made ([`pipe_server`] sets the user SID), and another user cannot set our SID as owner (that needs
/// `SeRestorePrivilege`, which an administrator has).
pub fn server_sid(pipe: &NamedPipeClient) -> io::Result<String> {
    let mut pid = 0;
    // SAFETY: the handle of a live pipe; `pid` is a valid out pointer.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let user = pid_sid(pid)?;
    let owner = owner_sid(pipe)?;
    if owner != user {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the owner of the pipe ({owner}) is not the user of the server ({user})"),
        ));
    }
    Ok(user)
}

/// The owner of the kernel object of `handle`, as `S-1-…`.
fn owner_sid(handle: &impl AsRawHandle) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
    let mut owner = std::ptr::null_mut();
    let mut sd = std::ptr::null_mut();
    // SAFETY: the handle is open; `owner` and `sd` are valid out pointers; the others may be null.
    let e = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    // SAFETY: `owner` points into `sd`, which lives until LocalFree.
    let s = unsafe { sid_text(owner) };
    // SAFETY: GetSecurityInfo gave `sd` for LocalFree.
    unsafe { LocalFree(sd) };
    s
}

/// The user SID of the client process of a connected pipe instance.
pub fn client_sid(pipe: &NamedPipeServer) -> io::Result<String> {
    let mut pid = 0;
    // SAFETY: the handle of a live pipe; `pid` is a valid out pointer.
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    pid_sid(pid)
}

/// The normalized path of the open `file`, as `\\?\C:\…` or `\\?\UNC\server\share\…`. Links are resolved.
pub fn final_path(file: &impl AsRawHandle) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: the handle is open; the buffer is writable for the length that we give.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(OsString::from_wide(&buf[..n]).into());
        }
        // Too small: `n` is the size with the NUL. At least one more, so the loop cannot stay at one size.
        buf.resize(n.max(buf.len() + 1), 0);
    }
}

/// Opens `path` to read, and only when its last part is not a link (as `O_NOFOLLOW`): the path of the open handle
/// must be the canonical folder of `path` and the same name. The check is on the open handle, so a later change of
/// the path has no effect. A link in a folder part: the caller compares [`final_path`] with its canonical path.
/// `lock`: other handles can only read the file while this one is open: nobody can write, rename or delete it (a
/// queue item, B5). Without `lock` they can (an HLS segment, which ffmpeg deletes).
pub fn open_checked(path: &Path, lock: bool) -> io::Result<File> {
    let share = if lock {
        FILE_SHARE_READ
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    };
    let file = OpenOptions::new().read(true).share_mode(share).open(path)?;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no file name"));
    };
    if final_path(&file)? != std::fs::canonicalize(dir)?.join(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a link in the path",
        ));
    }
    Ok(file)
}

/// A new handle of the open `file`, with its own file offset, for the standard input of a tool. A handle from
/// `try_clone` shares the offset: ffmpeg does not seek to the start, so a second run reads from where the first
/// stopped. The open is by the path of the handle, and the new handle must be the same file (volume and file
/// index); a lock of `file` stays on `file`.
pub fn reopen(file: &File) -> io::Result<File> {
    let new = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(final_path(file)?)?;
    if file_id(&new)? != file_id(file)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the file changed",
        ));
    }
    Ok(new)
}

/// The volume serial number and the file index of the open `file`.
fn file_id(file: &File) -> io::Result<(u32, u32, u32)> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // SAFETY: a plain C struct; all zero is a valid value.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open; `i` is a valid out pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut i) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let id = (i.dwVolumeSerialNumber, i.nFileIndexHigh, i.nFileIndexLow);
    // A file system without file IDs gives 0: two files would compare equal, so no ID is an error.
    // ponytail: ReFS has 128-bit IDs; the 64 bits here can be the same for two files there. GetFileInformationByHandleEx
    // with FileIdInfo gives the full ID.
    if id.1 == 0 && id.2 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the file system gives no file ID",
        ));
    }
    Ok(id)
}

/// Clears the inherit flag of the standard handles of this process, so that a child does not get them. A later
/// `Stdio::inherit` still works: std gives the child a new inheritable copy.
pub fn no_inherit_std_handles() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle has no preconditions.
        let h = unsafe { GetStdHandle(which) };
        // No standard handle (a GUI start, or a detached process).
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: `h` is a standard handle of this process.
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// A job object for the tool processes (B5, REQ-ARC-007 on Windows): each process in it has at most `memory` bytes
/// of committed memory, a crash ends it without a dialog, and all processes end when the daemon ends (the last
/// handle of the job closes).
pub struct Job(Owned);

// SAFETY: a job handle is a kernel handle; any thread can use it, and the job object has its own lock.
unsafe impl Send for Job {}
// SAFETY: as for `Send`: `assign` only passes the handle to the kernel.
unsafe impl Sync for Job {}

impl Job {
    pub fn new(memory: u64) -> io::Result<Self> {
        Self::with(memory, false)
    }

    /// The job of the launcher (`sandbox`): also only one process (the tool cannot start another one). It has no UI
    /// limits: the launcher runs in the outer job of the daemon, and a nested job cannot have UI limits (Microsoft
    /// "Nested Jobs", AssignProcessToJobObject). The AppContainer keeps most desktop objects from the tool (B5 row).
    pub fn sandbox(memory: u64) -> io::Result<Self> {
        Self::with(memory, true)
    }

    fn with(memory: u64, sandbox: bool) -> io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // SAFETY: both pointers may be null: no attributes, no name.
        let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(Owned(h));
        // SAFETY: a plain C struct; all zero is a valid value.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        info.ProcessMemoryLimit = usize::try_from(memory).unwrap_or(usize::MAX);
        if sandbox {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit = 1;
        }
        // SAFETY: the handle is a job; `info` is valid for its size during the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.0.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Puts the process `process` (a process handle) into the job.
    pub fn assign(&self, process: std::os::windows::io::RawHandle) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both are open handles: the job of `self`, and the process of a live child.
        if unsafe { AssignProcessToJobObject(self.0.0, process.cast()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type R = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn pipe_sids_and_first_instance() -> R {
        let me = user_sid()?;
        assert!(me.starts_with("S-1-"), "{me}");
        let name = pipe_name(&format!("{me}-test-{}", std::process::id()));
        let server = pipe_server(&name, &me, true)?;
        let client = open_pipe(&name)?;
        server.connect().await?;
        assert_eq!(server_sid(&client)?, me);
        assert_eq!(owner_sid(&client)?, me, "the owner check is reached");
        assert_eq!(client_sid(&server)?, me);
        assert!(
            pipe_server(&name, "S-1-5-18)(A;;GA;;;WD", false).is_err(),
            "SDDL injection"
        );
        Ok(())
    }

    #[test]
    fn final_path_of_a_long_name() -> R {
        let dir = std::env::temp_dir().join(format!("sjurygg-win-{}", std::process::id()));
        let deep = (0..6).fold(dir.clone(), |d, i| {
            d.join(format!("{i} {}", "b".repeat(98)))
        });
        std::fs::create_dir_all(&deep)?;
        let file = deep.join("x.mkv");
        std::fs::write(&file, b"x")?;
        let p = final_path(&std::fs::File::open(&file)?)?;
        std::fs::remove_dir_all(&dir)?;
        assert!(p.to_string_lossy().starts_with(r"\\?\"), "{}", p.display());
        assert!(
            p.ends_with("x.mkv") && p.as_os_str().len() > 512,
            "{}",
            p.display()
        );
        Ok(())
    }

    #[test]
    fn open_checked_refuses_links_and_locks() -> R {
        let dir = std::env::temp_dir().join(format!("sjurygg-oc-{}", std::process::id()));
        // A failed run leaves its files, and wine reuses process IDs.
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real)?;
        let file = real.join("a b.mkv");
        std::fs::write(&file, b"x")?;
        let checked = |p: &Path, lock| open_checked(p, lock).map(drop);
        // `..` in the path: the canonical folder is the same.
        checked(&real.join("..").join("real").join("a b.mkv"), true)?;
        {
            let held = open_checked(&file, true)?;
            assert!(
                std::fs::remove_file(&file).is_err(),
                "delete of a locked item"
            );
            assert!(
                OpenOptions::new().write(true).open(&file).is_err(),
                "write of a locked item"
            );
            assert!(File::open(&file).is_ok(), "a reader of a locked item");
            drop(held);
        }
        {
            let _segment = open_checked(&file, false)?;
            assert!(
                OpenOptions::new().write(true).open(&file).is_ok(),
                "write of a segment"
            );
        }
        // A file link as the last part, and a folder link in a folder part.
        let mut links = 0;
        if std::os::windows::fs::symlink_file(&file, dir.join("link.mkv")).is_ok() {
            assert!(checked(&dir.join("link.mkv"), true).is_err(), "file link");
            links += 1;
        }
        if std::os::windows::fs::symlink_dir(&real, dir.join("via")).is_ok() {
            // As `O_NOFOLLOW`: only the last part. The caller compares the path of the open file with its
            // canonical path (`sources::open_media`), and that finds the link.
            let via = dir.join("via").join("a b.mkv");
            let f = open_checked(&via, true)?;
            assert_ne!(final_path(&f)?, via, "folder link");
            assert_eq!(final_path(&f)?, std::fs::canonicalize(&file)?);
            links += 1;
        }
        std::fs::remove_dir_all(&dir)?;
        // Not a pass without the link cases: a symbolic link needs a right or the developer mode.
        assert_eq!(links, 2, "no symbolic links on this system");
        Ok(())
    }

    /// A handle from `try_clone` shares the file offset (the control); one from `reopen` starts at 0. `reopen`
    /// works while the file is locked, and the lock stays.
    #[test]
    fn reopen_has_its_own_offset() -> R {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("sjurygg-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("a.mkv");
        std::fs::write(&path, b"abcdef")?;
        let held = open_checked(&path, true)?;
        let mut first = [0u8; 3];
        held.try_clone()?.read_exact(&mut first)?;
        let mut rest = [0u8; 3];
        held.try_clone()?.read_exact(&mut rest)?;
        assert_eq!(&rest, b"def", "control: try_clone shares the offset");
        let mut again = [0u8; 6];
        reopen(&held)?.read_exact(&mut again)?;
        assert_eq!(&again, b"abcdef");
        assert!(std::fs::remove_file(&path).is_err(), "the lock stays");
        drop(held);
        // A file that another program has open for writing cannot become a locked item.
        let writer = OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)?;
        assert!(
            open_checked(&path, true).is_err(),
            "lock of a file open for writing"
        );
        open_checked(&path, false)?;
        drop(writer);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// A grandchild that starts after `no_inherit_std_handles` does not hold the stdout pipe of its parent: the
    /// reader gets EOF when the child ends, not when the grandchild ends (`sjurygg … | more`). The control is
    /// the same chain without the call.
    #[test]
    fn std_handles_do_not_reach_a_grandchild() -> R {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let me = std::env::current_exe()?;
        let test = [
            "--exact",
            "tests::std_handles_do_not_reach_a_grandchild",
            "--nocapture",
        ];
        match std::env::var("SJURYGG_WIN_ROLE").as_deref() {
            Ok("grandchild") => {
                std::thread::sleep(std::time::Duration::from_secs(4));
                std::process::exit(0);
            }
            Ok(role) => {
                if role == "child" {
                    no_inherit_std_handles();
                }
                Command::new(&me)
                    .args(test)
                    .env("SJURYGG_WIN_ROLE", "grandchild")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                std::process::exit(0);
            }
            Err(_) => {}
        }
        let eof_after = |role: &str| -> Result<std::time::Duration, Box<dyn std::error::Error>> {
            let t = std::time::Instant::now();
            let mut c = Command::new(&me)
                .args(test)
                .env("SJURYGG_WIN_ROLE", role)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut out = Vec::new();
            c.stdout.take().ok_or("no stdout")?.read_to_end(&mut out)?;
            c.wait()?;
            Ok(t.elapsed())
        };
        let control = eof_after("control")?;
        let fixed = eof_after("child")?;
        assert!(
            control.as_secs() >= 3,
            "control: the grandchild holds the pipe ({control:?})"
        );
        assert!(
            fixed.as_secs() < 3,
            "EOF waited for the grandchild ({fixed:?})"
        );
        Ok(())
    }

    /// A process in the job cannot commit more than the limit; one under the limit runs. The control is the same
    /// program without the job.
    #[test]
    fn job_limits_the_memory() -> R {
        // `cmd /c` with a 300 MB environment variable is not enough: a program that commits memory is needed. This
        // test binary is one: with SJURYGG_WIN_ALLOC it takes that many MiB and exits.
        if let Some(mib) = std::env::var_os("SJURYGG_WIN_ALLOC") {
            let mib: usize = mib.to_string_lossy().parse()?;
            let v = vec![1u8; mib << 20];
            std::process::exit(i32::from(v[v.len() / 2]));
        }
        let me = std::env::current_exe()?;
        let run = |mib: u32, job: Option<&Job>| -> Result<bool, Box<dyn std::error::Error>> {
            let mut c = std::process::Command::new(&me)
                .args(["--exact", "tests::job_limits_the_memory", "--nocapture"])
                .env("SJURYGG_WIN_ALLOC", mib.to_string())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            if let Some(j) = job {
                j.assign(std::os::windows::io::AsRawHandle::as_raw_handle(&c))?;
            }
            Ok(c.wait()?.code() == Some(1))
        };
        let job = Job::new(256 << 20)?;
        assert!(run(512, None)?, "control: 512 MiB without the job");
        assert!(run(64, Some(&job))?, "64 MiB in the job");
        assert!(!run(512, Some(&job))?, "512 MiB in a job of 256 MiB");
        Ok(())
    }
}
