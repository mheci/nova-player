//! Minimal xattr shim.
//!
//! `zed-async-tar 0.5.0-zed` only calls `xattr::set` while unpacking archives.
//! Upstream `xattr 0.2.3` references `libc::ENOATTR`, which current libc no
//! longer exports on Linux. This crate keeps the same 0.2 API surface used by
//! that dependency and delegates to `setxattr(2)`.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

#[cfg(unix)]
pub fn set<P: AsRef<Path>, N: AsRef<OsStr>>(
    path: P,
    name: N,
    value: &[u8],
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_ref().as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let name = std::ffi::CString::new(name.as_ref().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))?;
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn set<P: AsRef<Path>, N: AsRef<OsStr>>(
    _: P,
    _: N,
    _: &[u8],
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "extended attributes are unsupported on this platform",
    ))
}
