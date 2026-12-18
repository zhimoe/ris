//! Workspace-anchored file operations used by rewind.
//!
//! Paths are interpreted relative to a canonical workspace root. On Unix every
//! intermediate directory is opened step by step with `O_NOFOLLOW|O_DIRECTORY`
//! from a held directory descriptor for the root, final files are checked with
//! `fstatat(AT_SYMLINK_NOFOLLOW)`, writes use a same-directory temp file plus
//! `renameat`, and deletes use `unlinkat`. A symlink swapped in before or
//! between operations is rejected instead of followed, so operations never
//! escape the root. Other platforms use equivalent step-by-step
//! `symlink_metadata` checks and `rename` (which replaces files atomically on
//! Windows without a delete-then-rename window).

use std::path::{Component, Path};

pub(crate) trait FileOps: Send + Sync {
    /// Read a regular file; `None` when the file or an ancestor is missing.
    fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String>;
    /// Atomically create or replace a regular file, creating parent directories.
    fn write(&self, rel: &str, data: &[u8]) -> Result<(), String>;
    /// Remove a regular file; missing files are a no-op.
    fn remove(&self, rel: &str) -> Result<(), String>;
}

fn validate_components(rel: &str) -> Result<Vec<String>, String> {
    if rel.is_empty() {
        return Err("empty path".into());
    }
    if rel.contains('\0') {
        return Err("path contains a NUL byte".into());
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err("absolute paths are not allowed".into());
    }
    let mut comps = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| "path component is not valid UTF-8".to_string())?;
                if s == "." || s == ".." {
                    return Err("dot path components are not allowed".into());
                }
                comps.push(s.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("path may not escape the workspace root".into());
            }
        }
    }
    if comps.is_empty() {
        return Err("path has no file component".into());
    }
    Ok(comps)
}

#[cfg(unix)]
mod imp {
    use super::{FileOps, validate_components};
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::Path;

    pub(crate) struct SafeWorkspace {
        root: OwnedFd,
    }

    fn last_err(action: &str, name: &str) -> String {
        format!("{action} `{name}`: {}", std::io::Error::last_os_error())
    }

    fn cstr(name: &str) -> Result<CString, String> {
        CString::new(name).map_err(|_| "path contains a NUL byte".to_string())
    }

    fn is_regular(st: &libc::stat) -> bool {
        (st.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    fn is_symlink(st: &libc::stat) -> bool {
        (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }

    impl SafeWorkspace {
        pub(crate) fn new(root: &Path) -> Result<Self, String> {
            let canon = root
                .canonicalize()
                .map_err(|e| format!("workspace `{}` is not accessible: {e}", root.display()))?;
            if !canon.is_dir() {
                return Err(format!(
                    "workspace `{}` is not a directory",
                    canon.display()
                ));
            }
            let c = cstr(&canon.to_string_lossy())?;
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(last_err("open workspace", &canon.display().to_string()));
            }
            Ok(Self {
                root: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }

        fn dup_root(&self) -> Result<OwnedFd, String> {
            let fd = unsafe { libc::fcntl(self.root.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                return Err(last_err("duplicate workspace descriptor", "."));
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }

        fn open_child_dir(dir: RawFd, name: &str) -> Result<OwnedFd, String> {
            let c = cstr(name)?;
            let fd = unsafe {
                libc::openat(
                    dir,
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                let hint = if err.raw_os_error() == Some(libc::ELOOP)
                    || err.raw_os_error() == Some(libc::ENOTDIR)
                {
                    " (symlink or non-directory component rejected)"
                } else {
                    ""
                };
                return Err(format!("open directory `{name}`: {err}{hint}"));
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }

        /// Open the parent directory of `comps`, optionally creating missing
        /// directories one component at a time. `Ok(None)` means an ancestor
        /// does not exist and `create` is false.
        fn open_parent(&self, comps: &[String], create: bool) -> Result<Option<OwnedFd>, String> {
            let mut cur = self.dup_root()?;
            for name in &comps[..comps.len() - 1] {
                match Self::open_child_dir(cur.as_raw_fd(), name) {
                    Ok(next) => cur = next,
                    Err(e) => {
                        if !create {
                            // Distinguish "missing" from "rejected symlink".
                            let c = cstr(name)?;
                            let mut st: libc::stat = unsafe { std::mem::zeroed() };
                            let rc = unsafe {
                                libc::fstatat(
                                    cur.as_raw_fd(),
                                    c.as_ptr(),
                                    &mut st,
                                    libc::AT_SYMLINK_NOFOLLOW,
                                )
                            };
                            if rc < 0
                                && std::io::Error::last_os_error().raw_os_error()
                                    == Some(libc::ENOENT)
                            {
                                return Ok(None);
                            }
                            return Err(e);
                        }
                        // Create the directory, then open it without following links.
                        let c = cstr(name)?;
                        let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c.as_ptr(), 0o755) };
                        if rc < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.raw_os_error() != Some(libc::EEXIST) {
                                return Err(format!("create directory `{name}`: {err}"));
                            }
                        }
                        cur = Self::open_child_dir(cur.as_raw_fd(), name)?;
                    }
                }
            }
            Ok(Some(cur))
        }

        fn lstat_child(parent: RawFd, name: &str) -> Result<Option<libc::stat>, String> {
            let c = cstr(name)?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc =
                unsafe { libc::fstatat(parent, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(None);
                }
                return Err(format!("stat `{name}`: {err}"));
            }
            Ok(Some(st))
        }

        fn check_final_not_link(parent: RawFd, name: &str) -> Result<bool, String> {
            match Self::lstat_child(parent, name)? {
                None => Ok(false),
                Some(st) if is_symlink(&st) => {
                    Err(format!("refusing to operate on symlink `{name}`"))
                }
                Some(st) if !is_regular(&st) => Err(format!("`{name}` is not a regular file")),
                Some(_) => Ok(true),
            }
        }
    }

    impl FileOps for SafeWorkspace {
        fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
            let comps = validate_components(rel)?;
            let Some(parent) = self.open_parent(&comps, false)? else {
                return Ok(None);
            };
            let name = &comps[comps.len() - 1];
            if !Self::check_final_not_link(parent.as_raw_fd(), name)? {
                return Ok(None);
            }
            let c = cstr(name)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(None);
                }
                if err.raw_os_error() == Some(libc::ELOOP) {
                    return Err(format!("refusing to follow symlink `{rel}`"));
                }
                return Err(format!("open `{rel}`: {err}"));
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } < 0 {
                return Err(last_err("stat", rel));
            }
            if !is_regular(&st) {
                return Err(format!("`{rel}` is not a regular file"));
            }
            let mut file = File::from(owned);
            let mut data = Vec::new();
            file.read_to_end(&mut data)
                .map_err(|e| format!("read `{rel}`: {e}"))?;
            Ok(Some(data))
        }

        fn write(&self, rel: &str, data: &[u8]) -> Result<(), String> {
            let comps = validate_components(rel)?;
            let Some(parent) = self.open_parent(&comps, true)? else {
                return Err(format!("parent of `{rel}` is unavailable"));
            };
            let name = &comps[comps.len() - 1];
            let existing_mode = match Self::lstat_child(parent.as_raw_fd(), name)? {
                None => 0o644,
                Some(st) if is_symlink(&st) => {
                    return Err(format!("refusing to operate on symlink `{name}`"));
                }
                Some(st) if !is_regular(&st) => {
                    return Err(format!("`{name}` is not a regular file"));
                }
                Some(st) => st.st_mode & 0o7777,
            };
            let tmp_name = format!(".ris-tmp-{}", uuid::Uuid::new_v4().simple());
            let tmp_c = cstr(&tmp_name)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    tmp_c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(format!(
                    "create temp file in `{rel}`: {}",
                    std::io::Error::last_os_error()
                ));
            }
            unsafe {
                libc::fchmod(fd, existing_mode as libc::mode_t);
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut file = File::from(owned);
            let write_res = file
                .write_all(data)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write `{rel}`: {e}"));
            drop(file);
            if let Err(e) = write_res {
                let _ = unsafe { libc::unlinkat(parent.as_raw_fd(), tmp_c.as_ptr(), 0) };
                return Err(e);
            }
            let name_c = cstr(name)?;
            let rc = unsafe {
                libc::renameat(
                    parent.as_raw_fd(),
                    tmp_c.as_ptr(),
                    parent.as_raw_fd(),
                    name_c.as_ptr(),
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                let _ = unsafe { libc::unlinkat(parent.as_raw_fd(), tmp_c.as_ptr(), 0) };
                return Err(format!("rename temp into `{rel}`: {err}"));
            }
            Ok(())
        }

        fn remove(&self, rel: &str) -> Result<(), String> {
            let comps = validate_components(rel)?;
            let Some(parent) = self.open_parent(&comps, false)? else {
                return Ok(());
            };
            let name = &comps[comps.len() - 1];
            if !Self::check_final_not_link(parent.as_raw_fd(), name)? {
                return Ok(());
            }
            let c = cstr(name)?;
            let rc = unsafe { libc::unlinkat(parent.as_raw_fd(), c.as_ptr(), 0) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(());
                }
                return Err(format!("remove `{rel}`: {err}"));
            }
            Ok(())
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{FileOps, validate_components};
    use std::fs;
    use std::path::{Path, PathBuf};

    pub(crate) struct SafeWorkspace {
        root: PathBuf,
    }

    impl SafeWorkspace {
        pub(crate) fn new(root: &Path) -> Result<Self, String> {
            let canon = root
                .canonicalize()
                .map_err(|e| format!("workspace `{}` is not accessible: {e}", root.display()))?;
            if !canon.is_dir() {
                return Err(format!(
                    "workspace `{}` is not a directory",
                    canon.display()
                ));
            }
            Ok(Self { root: canon })
        }

        /// Verify every prefix through `comps[..len-1]`, creating missing
        /// directories only when `create` is true. Returns the joined path.
        fn checked_path(&self, comps: &[String], create: bool) -> Result<Option<PathBuf>, String> {
            let mut path = self.root.clone();
            for name in &comps[..comps.len() - 1] {
                path.push(name);
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(format!("refusing to follow symlink `{name}`"));
                        }
                        if !meta.is_dir() {
                            return Err(format!("`{name}` is not a directory"));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if !create {
                            return Ok(None);
                        }
                        fs::create_dir(&path)
                            .map_err(|e| format!("create directory `{name}`: {e}"))?;
                    }
                    Err(e) => return Err(format!("stat `{name}`: {e}")),
                }
            }
            path.push(&comps[comps.len() - 1]);
            Ok(Some(path))
        }

        fn check_final(path: &Path, rel: &str) -> Result<bool, String> {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    Err(format!("refusing to operate on symlink `{rel}`"))
                }
                Ok(meta) if !meta.is_file() => Err(format!("`{rel}` is not a regular file")),
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(format!("stat `{rel}`: {e}")),
            }
        }
    }

    impl FileOps for SafeWorkspace {
        fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
            let comps = validate_components(rel)?;
            let Some(path) = self.checked_path(&comps, false)? else {
                return Ok(None);
            };
            if !Self::check_final(&path, rel)? {
                return Ok(None);
            }
            fs::read(&path)
                .map(Some)
                .map_err(|e| format!("read `{rel}`: {e}"))
        }

        fn write(&self, rel: &str, data: &[u8]) -> Result<(), String> {
            let comps = validate_components(rel)?;
            let Some(path) = self.checked_path(&comps, true)? else {
                return Err(format!("parent of `{rel}` is unavailable"));
            };
            Self::check_final(&path, rel)?;
            let parent = path.parent().unwrap_or(&self.root);
            let tmp = parent.join(format!(".ris-tmp-{}", uuid::Uuid::new_v4().simple()));
            fs::write(&tmp, data).map_err(|e| format!("write `{rel}`: {e}"))?;
            match fs::rename(&tmp, &path) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    Err(format!("rename temp into `{rel}`: {e}"))
                }
            }
        }

        fn remove(&self, rel: &str) -> Result<(), String> {
            let comps = validate_components(rel)?;
            let Some(path) = self.checked_path(&comps, false)? else {
                return Ok(());
            };
            if !Self::check_final(&path, rel)? {
                return Ok(());
            }
            fs::remove_file(&path).map_err(|e| format!("remove `{rel}`: {e}"))
        }
    }
}

pub(crate) use imp::SafeWorkspace;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_read_write_remove_and_permission_preservation() {
        let ws = tempfile::tempdir().unwrap();
        let safe = SafeWorkspace::new(ws.path()).unwrap();
        assert_eq!(safe.read("dir/a.txt").unwrap(), None);
        safe.write("dir/a.txt", b"one").unwrap();
        assert_eq!(safe.read("dir/a.txt").unwrap(), Some(b"one".to_vec()));
        safe.write("dir/a.txt", b"two").unwrap();
        assert_eq!(safe.read("dir/a.txt").unwrap(), Some(b"two".to_vec()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = ws.path().join("dir/a.txt");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
            safe.write("dir/a.txt", b"three").unwrap();
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
        safe.remove("dir/a.txt").unwrap();
        assert_eq!(safe.read("dir/a.txt").unwrap(), None);
        // Missing remove is a no-op.
        safe.remove("dir/a.txt").unwrap();
    }

    #[test]
    fn rejects_lexical_escapes() {
        let ws = tempfile::tempdir().unwrap();
        let safe = SafeWorkspace::new(ws.path()).unwrap();
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "a/./../x"] {
            assert!(safe.read(bad).is_err(), "read {bad}");
            assert!(safe.write(bad, b"x").is_err(), "write {bad}");
            assert!(safe.remove(bad).is_err(), "remove {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_intermediate_and_final_paths_without_touching_target() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("victim.txt");
        std::fs::write(&target, b"keep-me").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::metadata(&target).unwrap();
        let mtime_before = (before.mtime(), before.mtime_nsec());

        // Intermediate directory symlink pointing outside.
        std::os::unix::fs::symlink(outside.path(), ws.path().join("linkdir")).unwrap();
        let safe = SafeWorkspace::new(ws.path()).unwrap();
        let err = safe.read("linkdir/victim.txt").unwrap_err();
        assert!(
            err.contains("symlink") || err.contains("not a directory"),
            "{err}"
        );
        assert!(safe.write("linkdir/victim.txt", b"pwned").is_err());
        assert!(safe.write("linkdir/new.txt", b"pwned").is_err());
        assert!(safe.remove("linkdir/victim.txt").is_err());

        // Final component symlink pointing outside.
        std::os::unix::fs::symlink(&target, ws.path().join("filelink.txt")).unwrap();
        assert!(safe.read("filelink.txt").is_err());
        assert!(safe.write("filelink.txt", b"pwned").is_err());
        assert!(safe.remove("filelink.txt").is_err());

        let after_write = std::fs::read(&target).unwrap();
        assert_eq!(after_write, b"keep-me");
        assert!(!outside.path().join("new.txt").exists());
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!(after.permissions().mode(), before.permissions().mode());
        assert_eq!((after.mtime(), after.mtime_nsec()), mtime_before);
    }
}
