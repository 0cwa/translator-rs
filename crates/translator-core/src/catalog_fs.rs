use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{Mode, OFlags, mkdirat, open, openat};

use super::planner::validate_relative_path;

/// Directory handle used to resolve validated paths without following links.
pub struct ContainedDir(OwnedFd);

impl ContainedDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(fd))
    }

    /// Check the opened directory is owned by this process and not writable by others.
    pub fn require_private_owner(&self) -> io::Result<()> {
        let stat = rustix::fs::fstat(&self.0)?;
        if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "directory must be owned by the effective user and not group/other writable",
            ));
        }
        Ok(())
    }

    pub fn open_child(&self, relative: &str) -> io::Result<Self> {
        let (parent, leaf) = self.parent(relative, false)?;
        let fd = openat(
            &parent,
            leaf.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(fd))
    }

    pub fn same_directory(&self, other: &Self) -> io::Result<bool> {
        let a = rustix::fs::fstat(&self.0)?;
        let b = rustix::fs::fstat(&other.0)?;
        Ok(a.st_dev == b.st_dev && a.st_ino == b.st_ino)
    }

    pub fn create_dir(&self, relative: &str) -> io::Result<ContainedDir> {
        let (parent, leaf) = self.parent(relative, true)?;
        mkdirat(&parent, leaf.as_str(), Mode::from_raw_mode(0o700))?;
        let fd = openat(
            &parent,
            leaf.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(ContainedDir(fd))
    }

    pub fn ensure_dir(&self, relative: &str) -> io::Result<()> {
        let (parent, leaf) = self.parent(relative, true)?;
        match mkdirat(&parent, leaf.as_str(), Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        openat(
            &parent,
            leaf.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(())
    }

    /// Enumerate a directory without following any component.
    pub fn entries(&self, relative: &str) -> io::Result<Vec<String>> {
        use rustix::fs::Dir;
        let (parent, name) = self.parent(relative, false)?;
        let fd = openat(
            &parent,
            name.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut dir = Dir::read_from(&fd)?;
        let mut names = Vec::new();
        while let Some(entry) = dir.read() {
            let entry = entry?;
            let name = entry
                .file_name()
                .to_str()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 staged entry"))?;
            if name != "." && name != ".." {
                validate_relative_path(name)?;
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    pub fn require_type(&self, relative: &str, directory: bool) -> io::Result<()> {
        use rustix::fs::{AtFlags, FileType, statat};
        let (parent, leaf) = self.parent(relative, false)?;
        let stat = statat(&parent, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        let expected = if directory {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        if FileType::from_raw_mode(stat.st_mode) == expected {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected staged object type",
            ))
        }
    }

    pub fn validate_tree(&self, relative: &str) -> io::Result<()> {
        use rustix::fs::{AtFlags, FileType, statat};
        let (parent, name) = self.parent(relative, false)?;
        let stat = statat(&parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Ok(()),
            FileType::Directory => {
                for entry in self.entries(relative)? {
                    self.validate_tree(&format!("{relative}/{entry}"))?;
                }
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid staged entry",
            )),
        }
    }

    /// Rename one entry between resolved parents, replacing a prior entry.
    pub fn publish(
        &self,
        source: &ContainedDir,
        from: &str,
        to: &str,
        remove_existing: bool,
    ) -> io::Result<()> {
        use rustix::fs::{AtFlags, FileType, renameat, statat};
        let (src, name) = source.parent(from, false)?;
        let stat = statat(&src, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile | FileType::Directory => (),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staged entry is not a file or directory",
                ));
            }
        }
        let (dst, target) = self.parent(to, true)?;
        if remove_existing {
            remove_entry(&dst, std::ffi::OsStr::new(&target))?;
        }
        renameat(&src, name.as_str(), &dst, target.as_str())?;
        Ok(())
    }

    /// Check an existing destination without creating any directories.
    pub fn preflight_file(&self, relative: &str) -> io::Result<()> {
        use rustix::fs::{AtFlags, FileType, statat};
        let (parent, leaf) = match self.parent(relative, false) {
            Ok(value) => value,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        match statat(&parent, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => Err(
                io::Error::new(io::ErrorKind::IsADirectory, "destination is a directory"),
            ),
            Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn remove_file(&self, relative: &str) -> io::Result<()> {
        use rustix::fs::{AtFlags, unlinkat};
        match self.parent(relative, false) {
            Ok((parent, leaf)) => match unlinkat(&parent, leaf.as_str(), AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
                Err(e) => Err(e.into()),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Remove a directory without unlinking a file or symlink at its name.
    pub fn remove_directory(&self, relative: &str) -> io::Result<()> {
        use rustix::fs::{AtFlags, unlinkat};
        let (parent, leaf) = match self.parent(relative, false) {
            Ok(value) => value,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let directory = match openat(
            &parent,
            leaf.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(directory) => directory,
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        remove_contents(&directory)?;
        match unlinkat(&parent, leaf.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove a relative entry without following symlinks in its parent path.
    pub fn remove(&self, relative: &str) -> io::Result<()> {
        match self.parent(relative, false) {
            Ok((parent, leaf)) => remove_entry(&parent, std::ffi::OsStr::new(&leaf)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Resolve existing parents before a group of mutations; missing parents are benign.
    pub fn check_parent(&self, relative: &str) -> io::Result<()> {
        match self.parent(relative, false) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Write a new file through its opened parent and atomically replace its name.
    pub fn write_atomic(&self, relative: &str, contents: &[u8]) -> io::Result<()> {
        use rustix::fs::{AtFlags, renameat, unlinkat};
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (parent, leaf) = self.parent(relative, true)?;
        let mut attempt = 0;
        loop {
            let name = format!(
                ".collieglot-marker-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match openat(
                &parent,
                name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => {
                    let result = (|| {
                        let mut file = std::fs::File::from(fd);
                        file.write_all(contents)?;
                        renameat(&parent, name.as_str(), &parent, leaf.as_str())?;
                        Ok(())
                    })();
                    if result.is_err() {
                        let _ = unlinkat(&parent, name.as_str(), AtFlags::empty());
                    }
                    return result;
                }
                Err(rustix::io::Errno::EXIST) if attempt < 100 => attempt += 1,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Open the parent of a relative destination, optionally creating directories.
    pub fn parent(&self, relative: &str, create: bool) -> io::Result<(OwnedFd, String)> {
        validate_relative_path(relative)?;
        let mut parts = relative.split('/').collect::<Vec<_>>();
        let leaf = parts.pop().expect("validated path").to_owned();
        let mut dir = rustix::io::dup(&self.0)?;
        for part in parts {
            if create {
                match mkdirat(&dir, part, Mode::from_raw_mode(0o700)) {
                    Ok(()) => (),
                    Err(rustix::io::Errno::EXIST) => (),
                    Err(error) => return Err(error.into()),
                }
            }
            dir = openat(
                &dir,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
        }
        Ok((dir, leaf))
    }
}

fn remove_entry(parent: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    use rustix::fs::{AtFlags, unlinkat};
    match openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(child) => {
            remove_contents(&child)?;
            unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        }
        Err(rustix::io::Errno::NOENT) => (),
        Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
            match unlinkat(parent, name, AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn remove_contents(directory: &OwnedFd) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let mut entries = rustix::fs::Dir::read_from(directory)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name != "." && name != ".." {
            remove_entry(directory, name)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn parent_rejects_symlinks_and_creates_contained_directories() {
        struct OwnedRoot(std::path::PathBuf);
        impl Drop for OwnedRoot {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let parent = std::env::var_os("COLLIEGLOT_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&parent).unwrap();
        let root = (0u32..)
            .find_map(|n| {
                let candidate =
                    parent.join(format!("collieglot-fs-test-{}-{n}", std::process::id()));
                match std::fs::create_dir(&candidate) {
                    Ok(()) => Some(OwnedRoot(candidate)),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create fixture: {e}"),
                }
            })
            .unwrap();
        let root = root.0.as_path();
        std::fs::create_dir_all(root.join("inside")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        symlink(root.join("outside"), root.join("inside/link")).unwrap();
        let dir = ContainedDir::open(&root.join("inside")).unwrap();
        assert!(dir.parent("link/file", true).is_err());
        assert!(!root.join("outside/file").exists());
        assert!(dir.write_atomic("link/marker", b"bad").is_err());
        assert!(!root.join("outside/marker").exists());
        dir.write_atomic("nested/marker", b"ok").unwrap();
        assert_eq!(
            std::fs::read(root.join("inside/nested/marker")).unwrap(),
            b"ok"
        );
        assert!(dir.parent("nested/file", true).is_ok());
        assert!(root.join("inside/nested").is_dir());
        use std::os::unix::ffi::OsStrExt;
        let opaque = std::ffi::OsStr::from_bytes(b"opaque-\xff");
        std::fs::write(root.join("inside/nested").join(opaque), b"x").unwrap();
        dir.remove("nested").unwrap();
        assert!(!root.join("inside/nested").exists());
    }
}
