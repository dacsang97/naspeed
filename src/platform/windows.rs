//! Windows side of `platform`. Windows has no mode bits: the read-only
//! attribute stands in for "no write bit", and every file is "executable"
//! by extension. Attributes live in alternate data streams.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    GetDiskFreeSpaceExW, GetFileInformationByHandle, SetFileTime,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetCurrentProcess, INFINITE, OpenProcess,
    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, SetPriorityClass, WaitForSingleObject,
};

/// NUL-terminated UTF-16 for Win32 calls.
pub(crate) fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Maps the write bits onto the read-only attribute.
#[allow(clippy::permissions_set_readonly_false)]
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    let readonly = mode & 0o222 == 0;
    if perms.readonly() == readonly {
        return Ok(());
    }
    perms.set_readonly(readonly);
    std::fs::set_permissions(path, perms)
}

/// Set `path`'s mtime to now from the clock NTFS stamps files with
/// (`GetSystemTimeAsFileTime`, one tick resolution), not the precise one:
/// a precise "now" can be newer than a timestamp cargo writes right after.
pub fn set_mtime_now(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    let mut now = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: writes the current system time into `now`.
    unsafe { GetSystemTimeAsFileTime(&mut now) };
    let ticks = (u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime);
    // 100 ns ticks since 1601-01-01 → seconds and nanoseconds since 1970.
    const UNIX_EPOCH_SECS: i64 = 11_644_473_600;
    let secs = (ticks / 10_000_000) as i64 - UNIX_EPOCH_SECS;
    let nanos = (ticks % 10_000_000) as u32 * 100;
    filetime::set_file_mtime(path, FileTime::from_unix_time(secs, nanos))
}

/// `0o444` for read-only files, else `0o644`.
pub fn mode_of(meta: &Metadata) -> u32 {
    if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

pub fn is_executable(meta: &Metadata) -> bool {
    meta.is_file()
}

/// A file or directory symlink, matching what `target` is. Needs Developer
/// Mode or the symlink privilege, like any symlink on Windows.
pub fn symlink(target: impl AsRef<Path>, link: &Path) -> io::Result<()> {
    let target = target.as_ref();
    let resolved = link.parent().map(|p| p.join(target));
    if resolved.is_some_and(|p| p.is_dir()) {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// `<exe>.old-<pid>-<n>`: where a running executable is moved aside.
fn aside_path(path: &Path, n: u32) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".old-{}-{n}", std::process::id()));
    name.into()
}

/// Deletes `<exe>.old-*` left behind by earlier replacements (best effort:
/// one still running stays until the next try).
fn remove_stale_asides(path: &Path) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_name()) else {
        return;
    };
    let prefix = format!("{}.old-", stem.to_string_lossy());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Moves `path` aside when it cannot be replaced or deleted because it is
/// running: Windows forbids deleting a running executable but allows
/// renaming it.
fn move_aside(path: &Path) -> io::Result<std::path::PathBuf> {
    let aside = aside_path(path, 0);
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

/// Puts `tmp` at `dst`, even while `dst` is running (it is moved aside).
/// If that still fails, the old `dst` is put back: cargo points at it.
pub fn replace_exe(tmp: &Path, dst: &Path) -> io::Result<()> {
    remove_stale_asides(dst);
    if std::fs::rename(tmp, dst).is_ok() {
        return Ok(());
    }
    let aside = if dst.exists() {
        Some(move_aside(dst)?)
    } else {
        None
    };
    if let Err(e) = std::fs::rename(tmp, dst) {
        if let Some(aside) = aside {
            let _ = std::fs::rename(aside, dst);
        }
        return Err(e);
    }
    remove_stale_asides(dst);
    Ok(())
}

/// Deletes a file; a read-only one too, on filesystems (FAT) where std
/// cannot delete it without clearing the attribute first.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            set_mode(path, 0o644)?;
            std::fs::remove_file(path)
        }
        other => other,
    }
}

/// Deletes an executable, moving it aside first if it is running.
pub fn remove_exe(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            move_aside(path)?;
            remove_stale_asides(path);
            Ok(())
        }
        other => other,
    }
}

fn file_information(path: &Path) -> Option<BY_HANDLE_FILE_INFORMATION> {
    // Backup semantics: directories can be opened too.
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    // SAFETY: valid handle owned by `file`; the struct is plain data.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some(info)
}

/// The volume serial number: clones never cross volumes.
pub fn device_of(path: &Path) -> Option<u64> {
    file_information(path).map(|i| u64::from(i.dwVolumeSerialNumber))
}

/// No file index from `Metadata` on stable Rust; stat memos fall back to
/// size and the 100 ns mtime.
pub fn file_index(_meta: &Metadata) -> u64 {
    0
}

/// Directories have no usable write bit on Windows; an existing directory
/// counts as writable and a failing write later means passthrough.
pub fn is_writable_dir(dir: &Path) -> bool {
    std::fs::metadata(dir).is_ok_and(|m| m.is_dir())
}

pub fn free_bytes(dir: &Path) -> Option<u64> {
    disk_space(dir).map(|(avail, _)| avail)
}

/// (bytes available to this user, total bytes) of the volume holding `dir`.
pub fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    let path = wide(dir);
    let mut avail = 0u64;
    let mut total = 0u64;
    // SAFETY: NUL-terminated path; the unused output may be null.
    let ok =
        unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut avail, &mut total, std::ptr::null_mut()) };
    (ok != 0).then_some((avail, total))
}

pub fn lower_priority() {
    // SAFETY: pseudo-handle of the current process.
    unsafe {
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// Appends `arg` to a command line the way the C runtime (and so the
/// child's `std::env::args`) splits it back: quoted when empty or holding
/// blanks, backslashes doubled only where a quote follows them.
fn append_arg(line: &mut Vec<u16>, arg: &OsStr) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let quote = arg.is_empty()
        || arg
            .encode_wide()
            .any(|c| c == u16::from(b' ') || c == u16::from(b'\t'));
    if quote {
        line.push(QUOTE);
    }
    let mut backslashes = 0;
    for c in arg.encode_wide() {
        if c == BACKSLASH {
            backslashes += 1;
        } else {
            if c == QUOTE {
                // The run before a quote is doubled, and the quote escaped.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(c);
    }
    if quote {
        // A trailing run must not escape the closing quote.
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

/// This process's environment with `cmd`'s changes applied, as the sorted
/// `NAME=value\0…\0` block `CreateProcessW` takes; `None` when `cmd` changes
/// nothing and the child can simply inherit. Names fold case, like Windows.
fn environment_block(cmd: &Command) -> Option<Vec<u16>> {
    let mut changes = cmd.get_envs().peekable();
    changes.peek()?;
    let fold = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let mut vars: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .map(|(name, value)| (fold(&name), (name, value)))
        .collect();
    for (name, value) in changes {
        match value {
            Some(value) => vars.insert(fold(name), (name.to_owned(), value.to_owned())),
            None => vars.remove(&fold(name)),
        };
    }
    let mut block = Vec::new();
    for (name, value) in vars.values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Some(block)
}

/// Start `cmd` as a background process that outlives the caller and return
/// its pid. `cmd`'s program must be the path of the executable; its stdio
/// settings are not used.
///
/// The child inherits no handles. A child started the usual way inherits
/// every inheritable handle of this process, among them the pipes cargo
/// reads a wrapper's output from, and cargo waits for the last holder of
/// those pipes before it takes the compile as finished: a detached helper
/// would stall the build for as long as it runs. It gets a console of its
/// own without a window and its own process group, so neither Ctrl-C in the
/// caller's terminal nor that terminal closing ends it.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<u32> {
    let program = cmd.get_program();
    let mut line = Vec::new();
    append_arg(&mut line, program);
    for arg in cmd.get_args() {
        line.push(u16::from(b' '));
        append_arg(&mut line, arg);
    }
    if line.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in a command-line argument",
        ));
    }
    line.push(0);
    let application = wide(Path::new(program));
    let environment = environment_block(cmd);
    let directory = cmd.get_current_dir().map(wide);
    // SAFETY: plain data; `cb` is the only field that must be set.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    // SAFETY: plain data, filled by the call.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a NUL-terminated buffer (the environment
    // block doubly) that outlives the call, or null; the command line is
    // mutable as the API requires; no handle is inherited.
    let ok = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment
                .as_ref()
                .map_or(std::ptr::null(), |block| block.as_ptr().cast()),
            directory
                .as_ref()
                .map_or(std::ptr::null(), |dir| dir.as_ptr()),
            &startup,
            &mut info,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles were just returned to us and are not used again.
    unsafe {
        CloseHandle(info.hThread);
        CloseHandle(info.hProcess);
    }
    Ok(info.dwProcessId)
}

/// Pid of the process that started this one (for a wrapper: cargo).
pub fn parent_pid() -> Option<u32> {
    let me = std::process::id();
    // SAFETY: a snapshot of the process list; closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: plain data; `dwSize` must be set before the first call.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut parent = None;
    // SAFETY: valid snapshot handle and a correctly sized entry.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
    while more != 0 {
        if entry.th32ProcessID == me {
            parent = Some(entry.th32ParentProcessID);
            break;
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    // SAFETY: the snapshot handle is ours.
    unsafe { CloseHandle(snapshot) };
    parent.filter(|pid| *pid != 0)
}

/// Block until process `pid` is gone, or `max` has passed (a pid can be
/// reused, so callers cap the wait). A process that cannot be opened counts
/// as gone.
pub fn wait_for_exit(pid: u32, max: Duration) {
    // SAFETY: returns null when the process is gone or not ours to watch.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return;
    }
    let millis = max.as_millis().min(u128::from(INFINITE - 1)) as u32;
    // SAFETY: valid process handle, closed right after the wait.
    unsafe {
        WaitForSingleObject(process, millis);
        CloseHandle(process);
    }
}

/// `user.naspeed.id` → `<path>:naspeed.id`
fn stream_path(path: &Path, name: &str) -> OsString {
    let mut s = path.as_os_str().to_owned();
    s.push(":");
    s.push(name.strip_prefix("user.").unwrap_or(name));
    s
}

pub fn get_attr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(stream_path(path, name)).ok()?;
    (data.len() <= 256).then_some(data)
}

/// Writes the stream through a handle whose timestamp updates are frozen:
/// writing a stream would otherwise bump the file's mtime, and cargo's
/// freshness checks compare mtimes. Times are put back only if a filesystem
/// ignored the freeze.
pub fn set_attr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let before = std::fs::metadata(path)?;
    if !before.is_file() {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    let mut stream = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(stream_path(path, name))?;
    let frozen = FILETIME {
        dwLowDateTime: u32::MAX,
        dwHighDateTime: u32::MAX,
    };
    // SAFETY: valid handle; all-ones FILETIME means "stop updating this".
    unsafe { SetFileTime(stream.as_raw_handle(), std::ptr::null(), &frozen, &frozen) };
    stream.write_all(value)?;
    drop(stream);
    let mtime = FileTime::from_last_modification_time(&before);
    if FileTime::from_last_modification_time(&std::fs::metadata(path)?) != mtime {
        filetime::set_file_times(path, FileTime::from_last_access_time(&before), mtime)?;
    }
    Ok(())
}
