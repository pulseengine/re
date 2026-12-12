//! Open a file beneath a directory handle (unix). Every component of the relative path is
//! opened with `openat` from the one before it, starting at the workspace root, and none of
//! them may be a link (`O_NOFOLLOW`). A directory swapped for a link after the confinement
//! check therefore cannot carry the operation outside the workspace: the walk stops at the
//! link instead of following it.

use std::ffi::CString;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use super::confine::Want;

/// Open `rel` beneath the directory `root`. `rel` must consist of plain names only. The
/// result is a regular file (a FIFO or device swapped in is refused, and opening one never
/// blocks).
pub(super) fn open(root: &Path, rel: &Path, want: Want) -> Result<File> {
    let names = names(rel)?;
    let Some((last, dirs)) = names.split_last() else {
        return Err(Error::new(ErrorKind::InvalidInput, "not a file"));
    };
    let dflags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    let mut dir = cvt(unsafe { libc::open(cstr(root.as_os_str().as_bytes())?.as_ptr(), dflags) })?;
    for name in dirs {
        dir = step(&dir, name, want == Want::Write)?;
    }
    let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    flags |= match want {
        Want::Read => libc::O_RDONLY,
        Want::Write => libc::O_WRONLY | libc::O_CREAT,
    };
    let mode: libc::c_uint = 0o666;
    // SAFETY: a valid directory fd and a NUL-terminated name; the result is checked.
    let fd = cvt(unsafe { libc::openat(dir.as_raw_fd(), last.as_ptr(), flags, mode) })?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// Open the directory `name` inside `dir`, never through a link; `create` makes it first when
/// it is missing.
fn step(dir: &OwnedFd, name: &CString, create: bool) -> Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY (both calls): a valid directory fd and a NUL-terminated name; results checked.
    let open = || cvt(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) });
    match open() {
        Err(e) if create && e.kind() == ErrorKind::NotFound => {
            if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                let e = Error::last_os_error();
                if e.kind() != ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
            open()
        }
        r => r,
    }
}

/// The plain names of `rel`; `.` is skipped, anything else (`..`, a root, a prefix) refused.
fn names(rel: &Path) -> Result<Vec<CString>> {
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(cstr(n.as_bytes())?),
            Component::CurDir => {}
            _ => return Err(Error::new(ErrorKind::InvalidInput, "not a plain name")),
        }
    }
    Ok(out)
}

fn cstr(b: &[u8]) -> Result<CString> {
    CString::new(b).map_err(|_| Error::new(ErrorKind::InvalidInput, "NUL in path"))
}

fn cvt(fd: libc::c_int) -> Result<OwnedFd> {
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: a freshly opened descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// `ws/sub/b.txt` inside, `out/b.txt` outside; removed on drop.
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp(tag: &str) -> (Tmp, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("re-beneath-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (ws, out) = (base.join("ws"), base.join("out"));
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(ws.join("sub/b.txt"), "inside\n").unwrap();
        std::fs::write(out.join("b.txt"), "secret\n").unwrap();
        (Tmp(base), ws.canonicalize().unwrap(), out)
    }

    fn read(ws: &Path, rel: &str) -> Result<String> {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut open(ws, Path::new(rel), Want::Read)?, &mut s)?;
        Ok(s)
    }

    /// A directory swapped for a link after the check: the walk stops at the link, for a read
    /// and for a write, and the file outside is untouched.
    #[test]
    fn a_directory_swapped_for_a_link_stops_the_walk() {
        let (_t, ws, out) = tmp("swap");
        assert_eq!(read(&ws, "sub/b.txt").unwrap(), "inside\n");
        std::fs::rename(ws.join("sub"), ws.join("was")).unwrap();
        symlink(&out, ws.join("sub")).unwrap();
        assert!(read(&ws, "sub/b.txt").is_err(), "read through the link");
        assert!(open(&ws, Path::new("sub/b.txt"), Want::Write).is_err());
        assert!(open(&ws, Path::new("sub/new/c.txt"), Want::Write).is_err());
        assert_eq!(
            std::fs::read_to_string(out.join("b.txt")).unwrap(),
            "secret\n"
        );
        assert!(!out.join("new").exists());
    }

    #[test]
    fn a_final_link_and_a_parent_name_are_refused() {
        let (_t, ws, out) = tmp("final");
        symlink(out.join("b.txt"), ws.join("l.txt")).unwrap();
        assert!(read(&ws, "l.txt").is_err());
        assert!(open(&ws, Path::new("l.txt"), Want::Write).is_err());
        assert!(
            read(&ws, "sub/../sub/b.txt").is_err(),
            "a .. is never walked"
        );
        assert!(read(&ws, "./sub/./b.txt").is_ok(), "a . is skipped");
    }

    #[test]
    fn a_write_makes_missing_directories_beneath_the_handle() {
        let (_t, ws, _) = tmp("mkdir");
        let f = open(&ws, Path::new("sub/x/y/c.txt"), Want::Write).unwrap();
        drop(f);
        assert!(ws.join("sub/x/y/c.txt").is_file());
        assert!(open(&ws, Path::new("sub/b.txt/c.txt"), Want::Write).is_err());
    }

    /// A FIFO swapped in for a file is refused without blocking the open.
    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let (_t, ws, _) = tmp("fifo");
        let name = cstr(ws.join("p").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let e = read(&ws, "p").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e}");
    }
}
