//! The launcher `sjurygg-sandbox.exe` (B5 on Windows). It starts one tool in an AppContainer
//! with no capabilities (no network, no user files, no other process) and in a job (memory limit, one process, no
//! UI limits, the tool ends with the launcher). The daemon starts it as:
//!
//! ```text
//! sjurygg-sandbox.exe --memory BYTES [--write FOLDER] -- TOOL ARGS…
//! sjurygg-sandbox.exe --remove
//! ```
//!
//! The tool gets the standard handles of the launcher and nothing else. Its command line is the text after `--`,
//! as the daemon wrote it. The exit code is the exit code of the tool. An error of the launcher gives [`FAILED`]
//! and one line on standard error.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
    GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SDDL_REVISION_1, SE_FILE_OBJECT, SetEntriesInAclW,
    SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACE_FLAGS, ACL, DACL_SECURITY_INFORMATION, FreeSid, GetSecurityDescriptorSacl, INHERIT_ONLY,
    LABEL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID, SECURITY_CAPABILITIES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::{Job, Owned, wide};

/// The name of the AppContainer profile. All tool runs share it, so they share one container SID (B5 row).
pub const PROFILE: &str = "sjurygg.ffmpeg";
/// The exit code of an error of the launcher itself (as `env` and `bwrap` on Linux use 125). A tool that exits
/// with 125 itself reads as an error of the launcher too. This is accepted: ffmpeg and ffprobe
/// report their own errors with other codes.
pub const FAILED: i32 = 125;
/// The file name of the launcher, next to `sjuryggd.exe`.
pub const LAUNCHER: &str = "sjurygg-sandbox.exe";

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`.
const HR_ALREADY_EXISTS: i32 = (0x8007_0000 | ERROR_ALREADY_EXISTS) as i32;

/// The program: runs the launcher and gives the exit code for `std::process::exit`.
pub fn main() -> i32 {
    match run() {
        // An NTSTATUS such as 0xC0000005 stays the same 32 bits.
        Ok(code) => code as i32,
        Err(e) => {
            eprintln!("sjurygg-sandbox: {e}");
            FAILED
        }
    }
}

/// The options before `--`.
#[derive(Debug, PartialEq)]
struct Options {
    memory: u64,
    write: Option<PathBuf>,
    tool: PathBuf,
}

/// `None`: `--remove`.
fn options(args: impl IntoIterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut args = args.into_iter();
    let (mut memory, mut write) = (None, None);
    loop {
        let a = args.next().ok_or("no -- and no tool")?;
        match a.to_str() {
            Some("--remove") if memory.is_none() && write.is_none() => {
                return match args.next() {
                    None => Ok(None),
                    Some(_) => Err("--remove takes no arguments".into()),
                };
            }
            Some("--memory") if memory.is_none() => {
                let v = args.next().ok_or("--memory needs a value")?;
                let v = v.to_str().and_then(|v| v.parse::<u64>().ok());
                memory = Some(
                    v.filter(|&v| v > 0)
                        .ok_or("--memory needs a number of bytes")?,
                );
            }
            Some("--write") if write.is_none() => {
                let v = PathBuf::from(args.next().ok_or("--write needs a folder")?);
                if !v.is_absolute() {
                    return Err("--write needs an absolute folder".into());
                }
                write = Some(v);
            }
            Some("--") => break,
            _ => return Err(format!("unknown option {}", a.to_string_lossy())),
        }
    }
    let tool = PathBuf::from(args.next().ok_or("no tool after --")?);
    if !tool.is_absolute() {
        return Err("the tool needs an absolute path".into());
    }
    Ok(Some(Options {
        memory: memory.ok_or("no --memory")?,
        write,
        tool,
    }))
}

/// The text after the first argument `--` of the command line `raw`, without the spaces before it: the command
/// line of the tool, exactly as the caller quoted it. The rules are those of the Microsoft C runtime and of Rust
/// `std::env::args`: the program name ends at the next quote when it starts with one, else at a space or tab. In
/// the other arguments, a quote after an even number of backslashes starts or ends a quoted part (`""` in a quoted
/// part is one quote), and a space or tab outside a quoted part ends the argument.
fn rest_after_dashes(raw: &[u16]) -> Option<&[u16]> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let space = |c: u16| c == u16::from(b' ') || c == u16::from(b'\t');
    // The program name, and its two quotes when it has them.
    let quotes = if raw.first() == Some(&QUOTE) { 2 } else { 0 };
    let mut i = program_name(raw)?.len() + quotes;
    loop {
        while i < raw.len() && space(raw[i]) {
            i += 1;
        }
        if i == raw.len() {
            return None;
        }
        let start = i;
        let (mut quoted, mut slashes) = (false, 0);
        while i < raw.len() && (quoted || !space(raw[i])) {
            match raw[i] {
                SLASH => slashes += 1,
                QUOTE if slashes % 2 == 0 => {
                    if quoted && raw.get(i + 1) == Some(&QUOTE) {
                        i += 1;
                    } else {
                        quoted = !quoted;
                    }
                    slashes = 0;
                }
                _ => slashes = 0,
            }
            i += 1;
        }
        if raw[start..i] == [u16::from(b'-'), u16::from(b'-')] {
            while i < raw.len() && space(raw[i]) {
                i += 1;
            }
            return Some(&raw[i..]);
        }
    }
}

/// The program name at the start of the command line `raw`, without its quotes: up to the second quote when it
/// starts with one, else up to a space or tab. `None`: no end quote.
fn program_name(raw: &[u16]) -> Option<&[u16]> {
    const QUOTE: u16 = b'"' as u16;
    if raw.first() == Some(&QUOTE) {
        let end = 1 + raw[1..].iter().position(|&c| c == QUOTE)?;
        return Some(&raw[1..end]);
    }
    let end = raw
        .iter()
        .position(|&c| c == u16::from(b' ') || c == u16::from(b'\t'))
        .unwrap_or(raw.len());
    Some(&raw[..end])
}

/// A SID that `CreateAppContainerProfile` or `DeriveAppContainerSidFromAppContainerName` gave. Freed on drop.
struct Sid(PSID);

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: the SID came from one of the two calls, which document `FreeSid` for it.
        unsafe { FreeSid(self.0) };
    }
}

/// The SID of the profile [`PROFILE`]: the first run makes the profile (a registry key and a folder in
/// `%LOCALAPPDATA%\Packages`), each later run finds it.
fn container_sid() -> io::Result<Sid> {
    let name = wide(OsStr::new(PROFILE));
    let text = wide(OsStr::new("sjurygg ffmpeg sandbox"));
    let mut sid: PSID = std::ptr::null_mut();
    // SAFETY: the strings end with a zero; no capabilities (null, 0); `sid` receives the new SID.
    let hr = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            text.as_ptr(),
            text.as_ptr(),
            std::ptr::null(),
            0,
            &mut sid,
        )
    };
    if hr == HR_ALREADY_EXISTS {
        // SAFETY: the name ends with a zero; `sid` receives the SID.
        let hr = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "no SID for the profile {PROFILE}: HRESULT {hr:#010x}"
            )));
        }
    } else if hr < 0 {
        return Err(io::Error::other(format!(
            "cannot make the profile {PROFILE}: HRESULT {hr:#010x}"
        )));
    }
    if sid.is_null() {
        return Err(io::Error::other("no container SID"));
    }
    Ok(Sid(sid))
}

/// `--remove`: deletes the profile (for the uninstaller). No profile is not an error.
fn remove() -> io::Result<()> {
    let name = wide(OsStr::new(PROFILE));
    // SAFETY: the name ends with a zero.
    let hr = unsafe { DeleteAppContainerProfile(name.as_ptr()) };
    if hr < 0 {
        return Err(io::Error::other(format!(
            "cannot remove the profile {PROFILE}: HRESULT {hr:#010x}"
        )));
    }
    Ok(())
}

/// Adds allow entries for `sid`, one for each `(access, inheritance)`, to the access list of the file or folder
/// `path`. The other entries stay. A path with a NULL access list (all access for everyone) does not change: a new
/// list would hold only these entries and lock out all other users.
fn grant(path: &Path, sid: &Sid, entries: &[(u32, ACE_FLAGS)]) -> io::Result<()> {
    let p = wide(path.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the path ends with a zero; only the DACL is asked for; `sd` owns the result and is freed below.
    let e = unsafe {
        GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    if dacl.is_null() {
        // SAFETY: `sd` came from GetNamedSecurityInfoW, which documents LocalFree.
        unsafe { LocalFree(sd) };
        return Ok(());
    }
    let list: Vec<EXPLICIT_ACCESS_W> = entries
        .iter()
        .map(|&(access, inherit)| EXPLICIT_ACCESS_W {
            grfAccessPermissions: access,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: inherit,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.0.cast(),
            },
        })
        .collect();
    let mut new: *mut ACL = std::ptr::null_mut();
    // SAFETY: `list` holds valid entries; `dacl` points into `sd`, which is still alive; `new` receives a
    // LocalAlloc block.
    let e = unsafe { SetEntriesInAclW(list.len() as u32, list.as_ptr(), dacl, &mut new) };
    // SAFETY: `sd` came from GetNamedSecurityInfoW, which documents LocalFree; `dacl` is not used after this.
    unsafe { LocalFree(sd) };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    // SAFETY: the path ends with a zero; `new` is a valid ACL; only the DACL changes.
    let e = unsafe {
        SetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new,
            std::ptr::null(),
        )
    };
    // SAFETY: `new` came from SetEntriesInAclW, which documents LocalFree.
    unsafe { LocalFree(new.cast()) };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    Ok(())
}

/// Gives the folder `dir` a Low mandatory label that its files and folders inherit (`S:(ML;OICI;NW;;;LW)`). The
/// tool runs at Low integrity, and the no-write-up rule keeps it from writing into a folder of Medium integrity,
/// also with an allow entry. Only the transcode folder gets the label.
fn label_low(dir: &Path) -> io::Result<()> {
    let sddl = wide(OsStr::new("S:(ML;OICI;NW;;;LW)"));
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` ends with a zero; `sd` receives a LocalAlloc block; the size pointer may be null.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let (mut present, mut defaulted, mut sacl) = (0, 0, std::ptr::null_mut());
    // SAFETY: `sd` is valid; the out pointers are valid; `sacl` points into `sd`.
    let ok = unsafe { GetSecurityDescriptorSacl(sd, &mut present, &mut sacl, &mut defaulted) };
    let e = if ok == 0 || present == 0 {
        Err(io::Error::other("no label in the descriptor"))
    } else {
        let p = wide(dir.as_os_str());
        // SAFETY: the path ends with a zero; `sacl` is valid while `sd` lives; only the label changes.
        match unsafe {
            SetNamedSecurityInfoW(
                p.as_ptr(),
                SE_FILE_OBJECT,
                LABEL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
                sacl,
            )
        } {
            0 => Ok(()),
            e => Err(io::Error::from_raw_os_error(e as i32)),
        }
    };
    // SAFETY: `sd` came from ConvertStringSecurityDescriptorToSecurityDescriptorW, which documents LocalFree;
    // `sacl` is not used after this.
    unsafe { LocalFree(sd) };
    e
}

/// The standard handles of the launcher, without null, invalid and repeated ones, each inheritable: the handle
/// list of the tool.
fn std_handles() -> io::Result<([HANDLE; 3], Vec<HANDLE>)> {
    let mut all = [std::ptr::null_mut(); 3];
    let mut list = Vec::new();
    for (n, which) in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .enumerate()
    {
        // SAFETY: GetStdHandle has no preconditions.
        let h = unsafe { GetStdHandle(which) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            continue;
        }
        all[n] = h;
        if !list.contains(&h) {
            // A handle list takes only inheritable handles. The list keeps every other handle from the tool.
            // SAFETY: `h` is a standard handle of this process.
            if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
                return Err(io::Error::last_os_error());
            }
            list.push(h);
        }
    }
    Ok((all, list))
}

/// A process thread attribute list. Deleted on drop.
struct Attributes(Vec<u8>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: the size query: a null list and a valid `size`. It fails with ERROR_INSUFFICIENT_BUFFER.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &mut size) };
        // 8 spare bytes: `list` moves the start to an 8-byte (pointer) boundary.
        let mut a = Attributes(vec![0; size + 8]);
        // SAFETY: the buffer has `size` bytes.
        if unsafe { InitializeProcThreadAttributeList(a.list(), count, 0, &mut size) } == 0 {
            // Not initialized: Drop must not delete it.
            a.0.clear();
            return Err(io::Error::last_os_error());
        }
        Ok(a)
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        let p = self.0.as_mut_ptr();
        // Pointer alignment inside the buffer (8 spare bytes).
        p.wrapping_add(p.align_offset(8)).cast()
    }

    /// Sets `attribute` to the `size` bytes at `value`. The value must stay alive until the process starts.
    fn set(
        &mut self,
        attribute: u32,
        value: *const std::ffi::c_void,
        size: usize,
    ) -> io::Result<()> {
        // SAFETY: the list is initialized; the caller keeps `value` alive and gives its size.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute as usize,
                value,
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // SAFETY: the list was initialized.
            unsafe { DeleteProcThreadAttributeList(self.list()) };
        }
    }
}

fn run() -> io::Result<u32> {
    let Some(o) = options(std::env::args_os().skip(1)).map_err(io::Error::other)? else {
        remove()?;
        return Ok(0);
    };
    // SAFETY: GetCommandLineW has no preconditions; the text lives as long as the process and ends with a zero.
    let raw = unsafe {
        let p = GetCommandLineW();
        std::slice::from_raw_parts(p, (0..).take_while(|&i| *p.add(i) != 0).count())
    };
    let rest =
        rest_after_dashes(raw).ok_or_else(|| io::Error::other("no -- in the command line"))?;
    // The rest must start with the tool of the options: the program that runs is the program that its command
    // line names.
    let tool: Vec<u16> = o.tool.as_os_str().encode_wide().collect();
    if program_name(rest) != Some(tool.as_slice()) {
        return Err(io::Error::other(
            "the command line after -- does not start with the tool",
        ));
    }
    // CreateProcessW can write into the command line: a copy, with a zero at the end.
    let mut line: Vec<u16> = rest.iter().copied().chain([0]).collect();
    let sid = container_sid()?;
    if let Some(dir) = &o.write {
        // The folder: read, write and remove its entries. `DELETE` only on the files and folders in it (inherit
        // only), so the tool cannot remove or rename the folder itself.
        let entries = [
            (
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_DELETE_CHILD,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            ),
            (DELETE, SUB_CONTAINERS_AND_OBJECTS_INHERIT | INHERIT_ONLY),
        ];
        grant(dir, &sid, &entries)
            .and_then(|()| label_low(dir))
            .map_err(|e| io::Error::other(format!("{}: {e}", dir.display())))?;
    }
    // The tool file only, never its folder. A tool in Program Files is readable already, and the user cannot
    // change its access list: the error is not used.
    let _ = grant(
        &o.tool,
        &sid,
        &[(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, NO_INHERITANCE)],
    );
    let job = Job::sandbox(o.memory)?;
    let (std, handles) = std_handles()?;
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: std::ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let jobs = [job.0.0];
    let mut attrs = Attributes::new(if handles.is_empty() { 2 } else { 3 })?;
    attrs.set(
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        (&raw const caps).cast(),
        size_of::<SECURITY_CAPABILITIES>(),
    )?;
    attrs.set(
        PROC_THREAD_ATTRIBUTE_JOB_LIST,
        jobs.as_ptr().cast(),
        size_of_val(&jobs),
    )?;
    if !handles.is_empty() {
        attrs.set(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            size_of_val(handles.as_slice()),
        )?;
    }
    // SAFETY: a plain C struct; all zero is a valid value.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        si.StartupInfo.hStdInput,
        si.StartupInfo.hStdOutput,
        si.StartupInfo.hStdError,
    ] = std;
    si.lpAttributeList = attrs.list();
    let system = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join("System32"))
        .ok_or_else(|| io::Error::other("SystemRoot is not set"))?;
    let (app, cwd) = (wide(o.tool.as_os_str()), wide(system.as_os_str()));
    // SAFETY: a plain C struct; all zero is a valid value.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: all strings end with a zero; `line` is writable; the attribute values (`caps`, `sid`, `jobs`,
    // `handles`) are alive; the environment of the launcher goes to the tool (null).
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            i32::from(!handles.is_empty()),
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
            std::ptr::null(),
            cwd.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::other(format!("{}: {e}", o.tool.display())));
    }
    let (process, _thread) = (Owned(pi.hProcess), Owned(pi.hThread));
    // SAFETY: `process` is the open handle of the tool.
    if unsafe { WaitForSingleObject(process.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    // SAFETY: `process` is open; `code` receives the exit code.
    if unsafe { GetExitCodeProcess(process.0, &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // `job` closes after the return: KILL_ON_JOB_CLOSE has nothing left to end.
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().collect()
    }

    fn rest(s: &str) -> Option<String> {
        rest_after_dashes(&w(s)).map(String::from_utf16_lossy)
    }

    #[test]
    fn rest_is_the_raw_tool_command_line() {
        let tool = r#""C:\Program Files\ffmpeg\bin\ffmpeg.exe" -i "a ""b""" -vf "x\"y" end"#;
        for line in [
            format!("sjurygg-sandbox.exe --memory 1 -- {tool}"),
            format!("\"C:\\a b\\sjurygg-sandbox.exe\" --memory 1 --  \t{tool}"),
            // A `--` in a quoted folder is not the end of the options; a backslash before the end quote stays.
            format!(r#"s.exe --memory 1 --write "C:\x -- y\\" -- {tool}"#),
            // A quote after one backslash is a plain quote: the quoted part goes on.
            format!(r#"s.exe --memory 1 --write "C:\x\" -- y" -- {tool}"#),
            // The program name ends at its second quote, also with a backslash before it.
            format!(r#""C:\a -- \"s.exe --memory 1 -- {tool}"#),
        ] {
            assert_eq!(rest(&line).as_deref(), Some(tool), "{line}");
        }
        assert_eq!(rest("s.exe --memory 1"), None);
        assert_eq!(
            rest("s.exe --memory 1 \"--\" t"),
            None,
            "a quoted -- is not --"
        );
        assert_eq!(rest("s.exe ---- t"), None);
        assert_eq!(rest("s.exe -- ").as_deref(), Some(""));
        assert_eq!(rest("\"s.exe"), None, "no end quote");
    }

    #[test]
    fn program_name_is_the_first_part() {
        let p = |s: &str| program_name(&w(s)).map(String::from_utf16_lossy);
        assert_eq!(p(r#""C:\a b\f.exe" -x"#).as_deref(), Some(r"C:\a b\f.exe"));
        assert_eq!(p(r"C:\f.exe -x").as_deref(), Some(r"C:\f.exe"));
        assert_eq!(p("C:\\f.exe\t-x").as_deref(), Some(r"C:\f.exe"));
        assert_eq!(p(r"C:\f.exe").as_deref(), Some(r"C:\f.exe"));
        assert_eq!(p(r#""C:\f.exe"#), None);
        assert_eq!(p("").as_deref(), Some(""));
    }

    #[test]
    fn options_are_strict() {
        let a = |v: &[&str]| options(v.iter().map(OsString::from));
        assert_eq!(a(&["--remove"]), Ok(None));
        assert_eq!(
            a(&["--memory", "5", "--write", r"C:\d", "--", r"C:\f.exe", "-x"]),
            Ok(Some(Options {
                memory: 5,
                write: Some(r"C:\d".into()),
                tool: r"C:\f.exe".into()
            }))
        );
        for bad in [
            &[][..],
            &["--remove", "x"],
            &["--memory", "5", "--remove"],
            &["--", r"C:\f.exe"],
            &["--memory", "0", "--", r"C:\f.exe"],
            &["--memory", "x", "--", r"C:\f.exe"],
            &["--memory", "5", "--memory", "6", "--", r"C:\f.exe"],
            &["--memory", "5", "--write", "rel", "--", r"C:\f.exe"],
            &["--memory", "5", "--", "ffmpeg.exe"],
            &["--memory", "5", "--"],
            &["--memory", "5", "-x", "--", r"C:\f.exe"],
        ] {
            assert!(a(bad).is_err(), "{bad:?}");
        }
    }
}
