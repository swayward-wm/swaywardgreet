//! Small filesystem helpers.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Read a regular file to a string. Opens with `O_NONBLOCK` so a stray FIFO
/// (or symlink to one) cannot block, then rejects anything that is not a
/// regular file. Symlinks to regular files are followed.
pub fn read_regular_to_string(path: &Path) -> Option<String> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    Some(s)
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[test]
    fn fifo_and_dirs_do_not_block_and_symlinks_work() {
        let d = std::env::temp_dir().join(format!("sg-fsutil-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let fifo = d.join("fifo");
        let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_regular_to_string(&fifo).is_none());
        let link = d.join("link-to-fifo");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        assert!(read_regular_to_string(&link).is_none());
        assert!(read_regular_to_string(&d).is_none());
        std::fs::write(d.join("f"), "hi").unwrap();
        std::os::unix::fs::symlink(d.join("f"), d.join("l")).unwrap();
        assert_eq!(read_regular_to_string(&d.join("l")).as_deref(), Some("hi"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
