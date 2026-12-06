//! Whole-process stdout silence for `--quiet`.
//!
//! The CLI has hundreds of `println!` sites and every command writes its human answer directly. A
//! per-command flag would have to touch all of them, and one missed site makes quiet a lie. Redirecting
//! descriptor 1 once, before dispatch, makes every writer silent: the command, a helper, or a child
//! process that inherits the descriptor. Errors use stderr and are untouched.
//!
//! Windows has no `dup2` for the Rust stdout handle, so it points `STD_OUTPUT_HANDLE` at `NUL` with
//! `SetStdHandle`; Unix duplicates `/dev/null` over `STDOUT_FILENO`.

use std::io;

/// Make writes to stdout disappear for the rest of the process.
pub fn silence_stdout() -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        let rc = unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // dup2 duplicated the descriptor; keeping the original open until exit is harmless and avoids
        // closing the number the process now uses for stdout.
        std::mem::forget(null);
        Ok(())
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let null = std::fs::OpenOptions::new().write(true).open("NUL")?;
        let handle = null.as_raw_handle() as *mut core::ffi::c_void;
        const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetStdHandle(n_std_handle: u32, h_handle: *mut core::ffi::c_void) -> i32;
        }
        if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(null);
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    {
        Ok(())
    }
}
