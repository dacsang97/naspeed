//! Windows stand-in for a build-script binary (see
//! `src/wrapper/build_script_run.rs`). Cargo runs build scripts as `.exe`
//! files, so the Unix shell launcher cannot be used there; `build.rs`
//! compiles this file and naspeed embeds it.
//!
//! naspeed writes a copy of this executable in place of the script binary and
//! appends a trailer after the PE image, which the loader ignores:
//! `<naspeed>\n<real binary>\n<binary hash>` (UTF-8), its length as a
//! little-endian `u64`, then `MAGIC`. Cargo hardlinks or copies the file
//! under another name, so the trailer travels with it. The launcher reads its
//! own file and runs `"<naspeed>" __build-script "<real>" <hash>` followed by
//! its own arguments exactly as it received them, or `"<real>"` and the
//! arguments when naspeed is gone, and exits with that process's code.
//!
//! `no_std` and linked against `kernel32` only: every target dir holds a
//! fresh copy per build script, and antivirus scanning on first execution
//! costs roughly in proportion to the file's size (16 ms for this one, 55 ms
//! for a 330 KB `std` binary on Windows 10).

#![no_std]
#![no_main]

use core::ffi::c_void;
use core::ptr::null_mut;

const MAGIC: &[u8; 16] = b"NASPEED-LAUNCH01";
/// The trailer is read from at most this many bytes at the end of the file.
const TAIL: usize = 16 * 1024;

const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x7;
const OPEN_EXISTING: u32 = 3;
const FILE_END: u32 = 2;
const INVALID_HANDLE_VALUE: isize = -1;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
const CP_UTF8: u32 = 65001;
const INFINITE: u32 = u32::MAX;

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_count_chars: u32,
    y_count_chars: u32,
    fill_attribute: u32,
    flags: u32,
    show_window: u16,
    reserved2_len: u16,
    reserved2: *mut u8,
    std_input: *mut c_void,
    std_output: *mut c_void,
    std_error: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: *mut c_void,
    thread: *mut c_void,
    process_id: u32,
    thread_id: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ExitProcess(code: u32) -> !;
    fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    fn GetCommandLineW() -> *const u16;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> isize;
    fn SetFilePointerEx(file: isize, distance: i64, new: *mut i64, method: u32) -> i32;
    fn ReadFile(file: isize, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void)
    -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetProcessHeap() -> *mut c_void;
    fn HeapAlloc(heap: *mut c_void, flags: u32, bytes: usize) -> *mut c_void;
    fn MultiByteToWideChar(
        page: u32,
        flags: u32,
        src: *const u8,
        src_len: i32,
        dst: *mut u16,
        dst_len: i32,
    ) -> i32;
    fn GetFileAttributesW(name: *const u16) -> u32;
    fn CreateProcessW(
        app: *const u16,
        command_line: *mut u16,
        process_security: *mut c_void,
        thread_security: *mut c_void,
        inherit_handles: i32,
        flags: u32,
        environment: *mut c_void,
        cwd: *const u16,
        startup: *mut StartupInfoW,
        info: *mut ProcessInformation,
    ) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
    fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
    fn GetStdHandle(which: u32) -> isize;
    fn lstrlenW(text: *const u16) -> i32;
    fn WriteFile(file: isize, buf: *const u8, len: u32, written: *mut u32, o: *mut c_void) -> i32;
}

/// The compiler may lower copies, fills and comparisons to these; there is
/// no CRT. Volatile accesses keep the loops from being lowered back.
#[unsafe(no_mangle)]
unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    let (d, s) = (dst.cast::<u8>(), src.cast::<u8>());
    for i in 0..n {
        unsafe { core::ptr::write_volatile(d.add(i), core::ptr::read_volatile(s.add(i))) };
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memset(dst: *mut c_void, c: i32, n: usize) -> *mut c_void {
    let d = dst.cast::<u8>();
    for i in 0..n {
        unsafe { core::ptr::write_volatile(d.add(i), c as u8) };
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    let (a, b) = (a.cast::<u8>(), b.cast::<u8>());
    for i in 0..n {
        let (x, y) = unsafe {
            (
                core::ptr::read_volatile(a.add(i)),
                core::ptr::read_volatile(b.add(i)),
            )
        };
        if x != y {
            return x as i32 - y as i32;
        }
    }
    0
}

/// Precompiled `core` references these MSVC runtime symbols: the float
/// marker, and the C++ unwinding personality (never called: this binary
/// aborts on panic).
#[unsafe(no_mangle)]
static _fltused: i32 = 0;

#[unsafe(no_mangle)]
extern "C" fn __CxxFrameHandler3() -> ! {
    fail(b"naspeed launcher: unexpected unwind\n")
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail(b"naspeed launcher: internal error\n")
}

fn fail(message: &[u8]) -> ! {
    unsafe {
        let mut written = 0;
        // STD_ERROR_HANDLE
        let err = GetStdHandle(-12i32 as u32);
        WriteFile(err, message.as_ptr(), message.len() as u32, &mut written, null_mut());
        ExitProcess(1)
    }
}

fn alloc<T>(count: usize) -> *mut T {
    let p = unsafe { HeapAlloc(GetProcessHeap(), 0, count * core::mem::size_of::<T>()) };
    if p.is_null() {
        fail(b"naspeed launcher: out of memory\n");
    }
    p.cast()
}

/// The last `TAIL` bytes (or fewer) of this executable.
fn own_tail() -> &'static [u8] {
    let path = alloc::<u16>(32768);
    let len = unsafe { GetModuleFileNameW(null_mut(), path, 32768) };
    if len == 0 || len >= 32768 {
        fail(b"naspeed launcher: cannot find its own path\n");
    }
    let file = unsafe {
        CreateFileW(
            path,
            GENERIC_READ,
            FILE_SHARE_READ_WRITE_DELETE,
            null_mut(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if file == INVALID_HANDLE_VALUE {
        fail(b"naspeed launcher: cannot open its own file\n");
    }
    let mut size = 0i64;
    if unsafe { SetFilePointerEx(file, 0, &mut size, FILE_END) } == 0 {
        fail(b"naspeed launcher: cannot size its own file\n");
    }
    let want = (size as usize).min(TAIL);
    let buf = alloc::<u8>(want);
    let mut at = 0;
    if unsafe { SetFilePointerEx(file, -(want as i64), &mut at, FILE_END) } == 0 {
        fail(b"naspeed launcher: cannot seek its own file\n");
    }
    let mut done = 0usize;
    while done < want {
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(file, buf.add(done), (want - done) as u32, &mut read, null_mut())
        };
        if ok == 0 || read == 0 {
            fail(b"naspeed launcher: cannot read its own file\n");
        }
        done += read as usize;
    }
    unsafe { CloseHandle(file) };
    unsafe { core::slice::from_raw_parts(buf, want) }
}

/// `(naspeed, real, hash)` from the trailer.
fn trailer(tail: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let end = tail.len().checked_sub(MAGIC.len())?;
    if &tail[end..] != MAGIC {
        return None;
    }
    let len_at = end.checked_sub(8)?;
    let mut len_bytes = [0u8; 8];
    len_bytes.copy_from_slice(&tail[len_at..end]);
    let len = u64::from_le_bytes(len_bytes) as usize;
    let payload = &tail[len_at.checked_sub(len)?..len_at];
    let mut parts = payload.split(|&b| b == b'\n');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// Appends UTF-8 `text` to `out` as UTF-16; returns the new length.
fn push_utf8(out: *mut u16, at: usize, cap: usize, text: &[u8]) -> usize {
    if text.is_empty() {
        return at;
    }
    let n = unsafe {
        MultiByteToWideChar(
            CP_UTF8,
            0,
            text.as_ptr(),
            text.len() as i32,
            out.add(at),
            (cap - at) as i32,
        )
    };
    if n <= 0 {
        fail(b"naspeed launcher: bad trailer text\n");
    }
    at + n as usize
}

fn push_wide(out: *mut u16, mut at: usize, cap: usize, text: &[u16]) -> usize {
    for &c in text {
        if at >= cap {
            fail(b"naspeed launcher: command line too long\n");
        }
        unsafe { *out.add(at) = c };
        at += 1;
    }
    at
}

/// This process's arguments after its own program name, as given
/// (leading whitespace kept), using the `CommandLineToArgvW` rule for it.
fn own_arguments() -> &'static [u16] {
    let line = unsafe { GetCommandLineW() };
    let len = unsafe { lstrlenW(line) } as usize;
    let line = unsafe { core::slice::from_raw_parts(line, len) };
    let mut i = 0;
    if line.first() == Some(&(b'"' as u16)) {
        i = 1;
        while i < line.len() && line[i] != b'"' as u16 {
            i += 1;
        }
        i = (i + 1).min(line.len());
    } else {
        while i < line.len() && line[i] != b' ' as u16 && line[i] != b'\t' as u16 {
            i += 1;
        }
    }
    &line[i..]
}

#[unsafe(no_mangle)]
pub extern "system" fn mainCRTStartup() -> ! {
    let tail = own_tail();
    let Some((naspeed, real, hash)) = trailer(tail) else {
        fail(b"naspeed launcher: no trailer\n");
    };
    let args = own_arguments();
    let cap = naspeed.len() + real.len() + hash.len() + args.len() + 64;
    let line = alloc::<u16>(cap);
    let quote = [b'"' as u16];

    // NUL-terminated naspeed path, to check that it still exists.
    let end = push_utf8(line, 0, cap, naspeed);
    push_wide(line, end, cap, &[0]);
    let naspeed_exists = unsafe { GetFileAttributesW(line) } != INVALID_FILE_ATTRIBUTES;

    let mut at = 0;
    if naspeed_exists {
        at = push_wide(line, at, cap, &quote);
        at = push_utf8(line, at, cap, naspeed);
        at = push_wide(line, at, cap, &quote);
        at = push_utf8(line, at, cap, b" __build-script ");
        at = push_wide(line, at, cap, &quote);
        at = push_utf8(line, at, cap, real);
        at = push_wide(line, at, cap, &quote);
        at = push_utf8(line, at, cap, b" ");
        at = push_utf8(line, at, cap, hash);
    } else {
        at = push_wide(line, at, cap, &quote);
        at = push_utf8(line, at, cap, real);
        at = push_wide(line, at, cap, &quote);
    }
    at = push_wide(line, at, cap, args);
    push_wide(line, at, cap, &[0]);

    let mut startup: StartupInfoW = unsafe { core::mem::zeroed() };
    startup.cb = core::mem::size_of::<StartupInfoW>() as u32;
    let mut info: ProcessInformation = unsafe { core::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            core::ptr::null(),
            line,
            null_mut(),
            null_mut(),
            1,
            0,
            null_mut(),
            core::ptr::null(),
            &mut startup,
            &mut info,
        )
    };
    if ok == 0 {
        fail(b"naspeed launcher: cannot start the build script\n");
    }
    let mut code = 1u32;
    unsafe {
        WaitForSingleObject(info.process, INFINITE);
        GetExitCodeProcess(info.process, &mut code);
        ExitProcess(code)
    }
}
