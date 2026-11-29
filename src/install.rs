use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::catalog::{CheckedDownloadPlan, DeletePlan, DownloadPlan, DownloadTask, TaskInstall};

const STAGING_DIR: &str = ".staging";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum DownloadEncoding {
    Identity,
    Gzip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum StageTarget {
    File {
        path: String,
        encoding: DownloadEncoding,
    },
    Zip {
        archive_path: String,
        unpack_dir: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Error))]
pub enum InstallError {
    Io {
        path: String,
        reason: String,
    },
    UnknownTask {
        install_path: String,
    },
    NotStaged {
        install_path: String,
    },
    ArchiveLayout {
        install_path: String,
        reason: String,
    },
    InstallRootChanged {
        staged_for: String,
        current: String,
    },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, reason } => write!(f, "{path}: {reason}"),
            Self::UnknownTask { install_path } => {
                write!(f, "{install_path} is not part of this installation")
            }
            Self::NotStaged { install_path } => write!(f, "{install_path} was not staged"),
            Self::ArchiveLayout {
                install_path,
                reason,
            } => write!(f, "{install_path}: {reason}"),
            Self::InstallRootChanged {
                staged_for,
                current,
            } => write!(
                f,
                "installation was staged for {staged_for} but the catalog now installs into {current}"
            ),
        }
    }
}

impl std::error::Error for InstallError {}

fn io_error(path: &Path, error: std::io::Error) -> InstallError {
    InstallError::Io {
        path: path.display().to_string(),
        reason: error.to_string(),
    }
}

// A plan's files land in a private staging directory first and move into the
// install root together on commit: the catalog reads a pack with only some of
// its files as needing repair, so packs can't land one by one. Hosts only fetch
// bytes into the targets handed out here.
pub struct Installation {
    install_root: PathBuf,
    staging_root: PathBuf,
    #[cfg(unix)]
    root_handle: crate::catalog::ContainedDir,
    #[cfg(unix)]
    staging_handle: crate::catalog::ContainedDir,
    #[cfg(unix)]
    staging_relative: String,
    plan: CheckedDownloadPlan,
    staged: Mutex<BTreeSet<String>>,
}

impl Installation {
    pub(crate) fn begin(install_root: &Path, plan: DownloadPlan) -> Result<Self, InstallError> {
        Self::begin_with_policy(install_root, plan, false)
    }

    /// Requires a pre-existing owned root and a caller-controlled ancestor namespace.
    pub(crate) fn begin_private(
        install_root: &Path,
        plan: DownloadPlan,
    ) -> Result<Self, InstallError> {
        Self::begin_with_policy(install_root, plan, true)
    }

    fn begin_with_policy(
        install_root: &Path,
        plan: DownloadPlan,
        private: bool,
    ) -> Result<Self, InstallError> {
        let plan = CheckedDownloadPlan::new(plan).map_err(|e| io_error(install_root, e))?;
        #[cfg(not(unix))]
        if private {
            return Err(io_error(
                install_root,
                std::io::Error::new(
                    ErrorKind::Unsupported,
                    "private storage ownership checks unavailable",
                ),
            ));
        }
        #[cfg(unix)]
        let (root_handle, staging_handle, staging_relative, staging_root) = {
            if !private {
                fs::create_dir_all(install_root).map_err(|e| io_error(install_root, e))?;
            }
            let root = crate::catalog::ContainedDir::open(install_root)
                .map_err(|e| io_error(install_root, e))?;
            if private {
                root.require_private_owner()
                    .map_err(|e| io_error(install_root, e))?;
            }
            root.ensure_dir(STAGING_DIR)
                .map_err(|e| io_error(install_root, e))?;
            if private {
                root.open_child(STAGING_DIR)
                    .and_then(|dir| dir.require_private_owner())
                    .map_err(|e| io_error(install_root, e))?;
            }
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let mut n = 0u32;
            loop {
                let relative = format!("{STAGING_DIR}/{}-{stamp}-{n}", std::process::id());
                match root.create_dir(&relative) {
                    Ok(stage) => {
                        break (root, stage, relative.clone(), install_root.join(relative));
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => n += 1,
                    Err(e) => return Err(io_error(install_root, e)),
                }
            }
        };
        #[cfg(not(unix))]
        let staging_root = create_unique_dir(&install_root.join(STAGING_DIR))?;
        Ok(Self {
            install_root: install_root.to_path_buf(),
            staging_root,
            #[cfg(unix)]
            root_handle,
            #[cfg(unix)]
            staging_handle,
            #[cfg(unix)]
            staging_relative,
            plan,
            staged: Mutex::new(BTreeSet::new()),
        })
    }

    pub(crate) fn install_root(&self) -> &Path {
        &self.install_root
    }

    #[cfg(unix)]
    pub(crate) fn root_handle(&self) -> &crate::catalog::ContainedDir {
        &self.root_handle
    }

    #[cfg(unix)]
    pub(crate) fn check_root_identity(&self, current: &Path) -> Result<(), InstallError> {
        let current_handle =
            crate::catalog::ContainedDir::open(current).map_err(|e| io_error(current, e))?;
        if !self
            .root_handle
            .same_directory(&current_handle)
            .map_err(|e| io_error(current, e))?
        {
            return Err(InstallError::InstallRootChanged {
                staged_for: self.install_root.display().to_string(),
                current: current.display().to_string(),
            });
        }
        Ok(())
    }

    pub(crate) fn delete_after(&self) -> &DeletePlan {
        &self.plan.plan().delete_after
    }

    pub fn stage_target(&self, task: &DownloadTask) -> Result<StageTarget, InstallError> {
        let task = self.planned(&task.install_path)?;
        let file = self.staged_file(&task.install_path);
        #[cfg(unix)]
        self.staging_handle
            .parent(&format!("files/{}", task.install_path), true)
            .map_err(|e| io_error(&file, e))?;
        #[cfg(not(unix))]
        create_parent_dir(&file)?;
        let path = file.display().to_string();
        let target = match &task.install {
            TaskInstall::Raw => StageTarget::File {
                path,
                encoding: DownloadEncoding::Identity,
            },
            TaskInstall::Gunzip => StageTarget::File {
                path,
                encoding: DownloadEncoding::Gzip,
            },
            TaskInstall::Zip { .. } => {
                let unpack_dir = self.unpack_dir(&task.install_path);
                #[cfg(unix)]
                self.staging_handle
                    .ensure_dir(&format!("unpacked/{}", task.install_path))
                    .map_err(|e| io_error(&unpack_dir, e))?;
                #[cfg(not(unix))]
                fs::create_dir_all(&unpack_dir).map_err(|e| io_error(&unpack_dir, e))?;
                StageTarget::Zip {
                    archive_path: path,
                    unpack_dir: unpack_dir.display().to_string(),
                }
            }
        };
        Ok(target)
    }

    pub fn mark_staged(&self, task: &DownloadTask) -> Result<(), InstallError> {
        let task = self.planned(&task.install_path)?;
        if !self.staged_file(&task.install_path).is_file() {
            return Err(InstallError::NotStaged {
                install_path: task.install_path.clone(),
            });
        }
        if let TaskInstall::Zip { archive } = &task.install {
            check_archive_layout(
                &self.unpack_dir(&task.install_path),
                &archive.root_dir,
                &task.install_path,
            )?;
        }
        self.staged
            .lock()
            .expect("staged set lock poisoned")
            .insert(task.install_path.clone());
        Ok(())
    }

    // An archive replaces only the entries it brings under its root directory:
    // other packs install files next to them (espeak dictionaries share the
    // espeak data directory). Staged plain files move after the archives, and
    // markers go last, so an archive only reads as installed once every file
    // is in place.
    #[cfg(unix)]
    pub(crate) fn move_into_place(&self) -> Result<(), InstallError> {
        let staged = std::mem::take(&mut *self.staged.lock().expect("staged set lock poisoned"));
        let tasks = self
            .plan
            .plan()
            .tasks
            .iter()
            .filter(|task| staged.contains(&task.install_path))
            .collect::<Vec<_>>();

        #[cfg(unix)]
        let destination = &self.root_handle;
        #[cfg(unix)]
        let source = &self.staging_handle;

        // Validate every staged object before publishing any of them.
        for task in &tasks {
            let path = format!("files/{}", task.install_path);
            source
                .require_type(&path, false)
                .map_err(|e| io_error(&self.staging_root, e))?;
            source
                .validate_tree(&path)
                .map_err(|e| io_error(&self.staging_root, e))?;
            if let TaskInstall::Zip { archive } = &task.install {
                let path = format!("unpacked/{}/{}", task.install_path, archive.root_dir);
                source
                    .require_type(&path, true)
                    .map_err(|e| io_error(&self.staging_root, e))?;
                source
                    .validate_tree(&path)
                    .map_err(|e| io_error(&self.staging_root, e))?;
            }
        }

        // Freeze the concrete archive entries before checking or publishing anything.
        let mut outputs: Vec<(String, String, bool, usize)> = Vec::new();
        let mut markers = Vec::new();
        for (owner, task) in tasks.iter().enumerate() {
            if let TaskInstall::Zip { archive } = &task.install {
                let source_relative =
                    format!("unpacked/{}/{}", task.install_path, archive.root_dir);
                for name in source
                    .entries(&source_relative)
                    .map_err(|e| io_error(&self.staging_root, e))?
                {
                    outputs.push((
                        format!("{source_relative}/{name}"),
                        format!("{}/{name}", archive.install_dir()),
                        true,
                        owner,
                    ));
                }
                markers.push((archive.marker.clone(), owner));
            }
            if !matches!(&task.install, TaskInstall::Zip { archive } if archive.delete_after_extract)
            {
                outputs.push((
                    format!("files/{}", task.install_path),
                    task.install_path.clone(),
                    false,
                    owner,
                ));
            }
        }
        fn overlaps(a: &str, b: &str) -> bool {
            a == b
                || a.strip_prefix(b).is_some_and(|tail| tail.starts_with('/'))
                || b.strip_prefix(a).is_some_and(|tail| tail.starts_with('/'))
        }
        let conflict = || {
            io_error(
                &self.install_root,
                std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "conflicting installation destinations",
                ),
            )
        };
        let mut markers_covered_by_archive = BTreeSet::new();
        for (i, (from, path, archive_output, owner)) in outputs.iter().enumerate() {
            crate::catalog::validate_mutation_path(path)
                .map_err(|e| io_error(&self.install_root, e))?;
            if outputs[..i]
                .iter()
                .any(|(_, other, _, _)| overlaps(path, other))
            {
                return Err(conflict());
            }
            for (marker, marker_owner) in &markers {
                if !overlaps(path, &marker.path) {
                    continue;
                }
                if !*archive_output || owner != marker_owner {
                    return Err(conflict());
                }
                let Some(tail) = marker.path.strip_prefix(path.as_str()) else {
                    return Err(conflict());
                };
                source
                    .require_type(from, !tail.is_empty())
                    .map_err(|e| io_error(&self.staging_root, e))?;
                if !tail.is_empty() {
                    source
                        .preflight_file(&format!("{from}{tail}"))
                        .map_err(|e| io_error(&self.staging_root, e))?;
                }
                markers_covered_by_archive.insert(*marker_owner);
            }
            if self
                .delete_after()
                .file_paths
                .iter()
                .chain(&self.delete_after().directory_paths)
                .any(|p| overlaps(path, p))
            {
                return Err(conflict());
            }
        }
        for (i, (marker, owner)) in markers.iter().enumerate() {
            if markers[..i]
                .iter()
                .any(|(other, _)| overlaps(&marker.path, &other.path))
                || self
                    .delete_after()
                    .file_paths
                    .iter()
                    .chain(&self.delete_after().directory_paths)
                    .any(|p| overlaps(&marker.path, p))
            {
                return Err(conflict());
            }
            if !markers_covered_by_archive.contains(owner) {
                destination
                    .preflight_file(&marker.path)
                    .map_err(|e| io_error(&self.install_root, e))?;
            }
        }
        for (_, target, archive, _) in &outputs {
            if *archive {
                destination.check_parent(target)
            } else {
                destination.preflight_file(target)
            }
            .map_err(|e| io_error(&self.install_root, e))?;
        }
        for path in self
            .delete_after()
            .file_paths
            .iter()
            .chain(&self.delete_after().directory_paths)
        {
            destination
                .check_parent(path)
                .map_err(|e| io_error(&self.install_root, e))?;
        }
        // Preserve archive-first, raw-second ordering while using the frozen list.
        for (from, target, archive, _) in outputs
            .iter()
            .filter(|entry| entry.2)
            .chain(outputs.iter().filter(|entry| !entry.2))
        {
            destination
                .publish(source, from, target, *archive)
                .map_err(|e| io_error(&self.install_root.join(target), e))?;
        }
        for (marker, _) in markers {
            crate::catalog::write_install_marker_in(destination, &marker)
                .map_err(|e| io_error(&self.install_root.join(&marker.path), e))?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn move_into_place(&self) -> Result<(), InstallError> {
        let staged = std::mem::take(&mut *self.staged.lock().expect("staged set lock poisoned"));
        let tasks = self
            .plan
            .plan()
            .tasks
            .iter()
            .filter(|task| staged.contains(&task.install_path))
            .collect::<Vec<_>>();

        for task in &tasks {
            let TaskInstall::Zip { archive } = &task.install else {
                continue;
            };
            let source_root = self.unpack_dir(&task.install_path).join(&archive.root_dir);
            let target_root = self.install_root.join(archive.install_dir());
            fs::create_dir_all(&target_root).map_err(|e| io_error(&target_root, e))?;
            for entry in fs::read_dir(&source_root).map_err(|e| io_error(&source_root, e))? {
                let entry = entry.map_err(|e| io_error(&source_root, e))?;
                let target = target_root.join(entry.file_name());
                remove_path(&target)?;
                fs::rename(entry.path(), &target).map_err(|e| io_error(&target, e))?;
            }
        }

        for task in &tasks {
            if let TaskInstall::Zip { archive } = &task.install
                && archive.delete_after_extract
            {
                continue;
            }
            let target = self.install_root.join(&task.install_path);
            create_parent_dir(&target)?;
            fs::rename(self.staged_file(&task.install_path), &target)
                .map_err(|e| io_error(&target, e))?;
        }

        for task in &tasks {
            if let TaskInstall::Zip { archive } = &task.install {
                crate::catalog::write_install_marker(&self.install_root, &archive.marker)
                    .map_err(|e| io_error(&self.install_root.join(&archive.marker.path), e))?;
            }
        }
        Ok(())
    }

    fn planned(&self, install_path: &str) -> Result<&DownloadTask, InstallError> {
        self.plan
            .plan()
            .tasks
            .iter()
            .find(|task| task.install_path == install_path)
            .ok_or_else(|| InstallError::UnknownTask {
                install_path: install_path.to_string(),
            })
    }

    fn staged_file(&self, install_path: &str) -> PathBuf {
        self.staging_root.join("files").join(install_path)
    }

    fn unpack_dir(&self, install_path: &str) -> PathBuf {
        self.staging_root.join("unpacked").join(install_path)
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        #[cfg(unix)]
        let result = self
            .root_handle
            .remove(&self.staging_relative)
            .map_err(|e| io_error(&self.staging_root, e));
        #[cfg(not(unix))]
        let result = remove_path(&self.staging_root);
        if let Err(error) = result {
            log::warn!("failed to discard staged installation: {error}");
        }
    }
}

// Staging left behind by a killed process is never committed. Only safe before
// this process begins any installation.
pub(crate) fn discard_abandoned(install_root: &Path) -> Result<(), InstallError> {
    #[cfg(unix)]
    {
        crate::catalog::ContainedDir::open(install_root)
            .and_then(|root| root.remove(STAGING_DIR))
            .map_err(|e| io_error(install_root, e))
    }
    #[cfg(not(unix))]
    {
        remove_path(&install_root.join(STAGING_DIR))
    }
}

fn check_archive_layout(
    unpack_dir: &Path,
    root_dir: &str,
    install_path: &str,
) -> Result<(), InstallError> {
    let mut names = fs::read_dir(unpack_dir)
        .map_err(|e| io_error(unpack_dir, e))?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .map_err(|e| io_error(unpack_dir, e))
        })
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    if names != [root_dir] || !unpack_dir.join(root_dir).is_dir() {
        return Err(InstallError::ArchiveLayout {
            install_path: install_path.to_string(),
            reason: format!("expected only {root_dir}/ at the top level, found {names:?}"),
        });
    }
    Ok(())
}

#[cfg(any(test, not(unix)))]
fn create_unique_dir(parent: &Path) -> Result<PathBuf, InstallError> {
    fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after 1970")
        .as_nanos();
    let mut attempt = 0u32;
    loop {
        let dir = parent.join(format!("{}-{stamp}-{attempt}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(io_error(&dir, e)),
        }
    }
}

#[cfg(any(test, not(unix)))]
fn create_parent_dir(path: &Path) -> Result<(), InstallError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent).map_err(|e| io_error(parent, e))
}

#[cfg(any(test, not(unix)))]
fn remove_path(path: &Path) -> Result<(), InstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(path, e)),
    };
    let removed = if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    removed.map_err(|e| io_error(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        FsPackInstallChecker, InstallMarker, ZipArchive, download_task_installed,
    };

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            Self(create_unique_dir(&std::env::temp_dir().join("translator-install-tests")).unwrap())
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            remove_path(&self.0).unwrap();
        }
    }

    fn espeak_core() -> DownloadTask {
        DownloadTask {
            pack_id: "tts-espeak-core".to_string(),
            install_path: "bin/espeak-ng-data.zip".to_string(),
            url: "https://example.invalid/espeak-ng-data.zip".to_string(),
            size_bytes: 1,
            install: TaskInstall::Zip {
                archive: ZipArchive {
                    extract_to: "bin".to_string(),
                    root_dir: "espeak-ng-data".to_string(),
                    delete_after_extract: true,
                    marker: InstallMarker {
                        path: "bin/espeak-ng-data/.install-info.json".to_string(),
                        version: 2,
                    },
                },
            },
        }
    }

    fn raw(install_path: &str) -> DownloadTask {
        DownloadTask {
            pack_id: "tts-espeak-dict".to_string(),
            install_path: install_path.to_string(),
            url: "https://example.invalid/raw".to_string(),
            size_bytes: 1,
            install: TaskInstall::Raw,
        }
    }

    fn plan(tasks: Vec<DownloadTask>) -> DownloadPlan {
        DownloadPlan {
            total_size: tasks.len() as u64,
            tasks,
            delete_after: DeletePlan::default(),
        }
    }

    fn write(path: impl AsRef<Path>, contents: &str) {
        create_parent_dir(path.as_ref()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn stage_zip(installation: &Installation, task: &DownloadTask, entries: &[(&str, &str)]) {
        let StageTarget::Zip {
            archive_path,
            unpack_dir,
        } = installation.stage_target(task).unwrap()
        else {
            panic!("zip task staged as a file");
        };
        write(&archive_path, "zip bytes");
        for (name, contents) in entries {
            write(Path::new(&unpack_dir).join(name), contents);
        }
    }

    fn stage_file(installation: &Installation, task: &DownloadTask, contents: &str) {
        let StageTarget::File { path, encoding } = installation.stage_target(task).unwrap() else {
            panic!("file task staged as a zip");
        };
        assert_eq!(encoding, DownloadEncoding::Identity);
        write(path, contents);
    }

    #[test]
    fn invalid_plan_is_rejected_before_staging() {
        let root = TempRoot::new();
        for path in [
            "../outside",
            "/absolute",
            "a/../outside",
            "a//b",
            "a\\b",
            "C:/outside",
            "",
        ] {
            assert!(
                Installation::begin(&root.0, plan(vec![raw(path)])).is_err(),
                "{path:?}"
            );
            assert!(!root.0.join(STAGING_DIR).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_install_checks_root_and_existing_staging_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new();
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o700)).unwrap();
        let installation = Installation::begin_private(&root.0, plan(vec![raw("a")])).unwrap();
        drop(installation);
        fs::set_permissions(root.0.join(STAGING_DIR), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(Installation::begin_private(&root.0, plan(vec![raw("a")])).is_err());
        fs::set_permissions(root.0.join(STAGING_DIR), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(Installation::begin_private(&root.0, plan(vec![raw("a")])).is_err());
        assert!(Installation::begin(&root.0, plan(vec![raw("a")])).is_ok());
    }

    #[test]
    fn conflicting_plans_fail_before_staging() {
        let root = TempRoot::new();
        for tasks in [
            vec![raw("a"), raw("a")],
            vec![raw("a"), raw("a/b")],
            vec![raw(".staging/file")],
        ] {
            assert!(Installation::begin(&root.0, plan(tasks)).is_err());
            assert!(!root.0.join(STAGING_DIR).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_link_is_rejected_and_cleanup_preserves_other_entries() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let outside = TempRoot::new();
        write(outside.0.join("keep"), "safe");
        symlink(&outside.0, root.0.join(STAGING_DIR)).unwrap();
        assert!(Installation::begin(&root.0, plan(vec![raw("a")])).is_err());
        discard_abandoned(&root.0).unwrap();
        assert_eq!(fs::read_to_string(outside.0.join("keep")).unwrap(), "safe");
        write(root.0.join("unrelated"), "safe");
        let installation = Installation::begin(&root.0, plan(vec![raw("a")])).unwrap();
        drop(installation);
        discard_abandoned(&root.0).unwrap();
        assert!(root.0.join("unrelated").exists());
    }

    #[test]
    fn archive_replaces_only_its_own_entries_and_reads_installed_after_commit() {
        let root = TempRoot::new();
        write(root.0.join("bin/espeak-ng-data/phontab"), "old");
        write(root.0.join("bin/espeak-ng-data/lang/stale"), "old");
        write(
            root.0.join("bin/espeak-ng-data/de_dict"),
            "installed by another pack",
        );
        let core = espeak_core();
        let dict = raw("bin/espeak-ng-data/ko_dict");
        let installation =
            Installation::begin(&root.0, plan(vec![core.clone(), dict.clone()])).unwrap();

        stage_zip(
            &installation,
            &core,
            &[
                ("espeak-ng-data/phontab", "new"),
                ("espeak-ng-data/lang/ko", "new"),
            ],
        );
        stage_file(&installation, &dict, "ko");
        installation.mark_staged(&core).unwrap();
        installation.mark_staged(&dict).unwrap();
        let checker = FsPackInstallChecker::new(&root.0);
        assert!(!download_task_installed(&checker, &core));

        installation.move_into_place().unwrap();

        let data = root.0.join("bin/espeak-ng-data");
        assert_eq!(fs::read_to_string(data.join("phontab")).unwrap(), "new");
        assert_eq!(fs::read_to_string(data.join("lang/ko")).unwrap(), "new");
        assert!(!data.join("lang/stale").exists());
        assert_eq!(
            fs::read_to_string(data.join("de_dict")).unwrap(),
            "installed by another pack"
        );
        assert_eq!(fs::read_to_string(data.join("ko_dict")).unwrap(), "ko");
        assert!(!root.0.join("bin/espeak-ng-data.zip").exists());
        assert!(download_task_installed(&checker, &core));
    }

    #[cfg(unix)]
    #[test]
    fn archive_marker_type_conflict_preserves_existing_output() {
        let root = TempRoot::new();
        write(root.0.join("bin/first"), "old");
        let first = raw("bin/first");
        let mut zip = espeak_core();
        if let TaskInstall::Zip { archive } = &mut zip.install {
            archive.marker.path = "bin/espeak-ng-data/marker".into();
        }
        let installation =
            Installation::begin(&root.0, plan(vec![first.clone(), zip.clone()])).unwrap();
        stage_file(&installation, &first, "new");
        stage_zip(&installation, &zip, &[("espeak-ng-data/marker/child", "x")]);
        installation.mark_staged(&first).unwrap();
        installation.mark_staged(&zip).unwrap();
        assert!(installation.move_into_place().is_err());
        assert_eq!(fs::read_to_string(root.0.join("bin/first")).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn archive_marker_beneath_regular_file_is_rejected() {
        let root = TempRoot::new();
        write(root.0.join("bin/first"), "old");
        let first = raw("bin/first");
        let mut zip = espeak_core();
        if let TaskInstall::Zip { archive } = &mut zip.install {
            archive.marker.path = "bin/espeak-ng-data/marker/child".into();
        }
        let installation =
            Installation::begin(&root.0, plan(vec![first.clone(), zip.clone()])).unwrap();
        stage_file(&installation, &first, "new");
        stage_zip(&installation, &zip, &[("espeak-ng-data/marker", "file")]);
        installation.mark_staged(&first).unwrap();
        installation.mark_staged(&zip).unwrap();
        assert!(installation.move_into_place().is_err());
        assert_eq!(fs::read_to_string(root.0.join("bin/first")).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn archive_regular_marker_can_be_replaced() {
        let root = TempRoot::new();
        let zip = espeak_core();
        let installation = Installation::begin(&root.0, plan(vec![zip.clone()])).unwrap();
        stage_zip(
            &installation,
            &zip,
            &[("espeak-ng-data/.install-info.json", "old")],
        );
        installation.mark_staged(&zip).unwrap();
        installation.move_into_place().unwrap();
        assert!(
            root.0
                .join("bin/espeak-ng-data/.install-info.json")
                .is_file()
        );
    }

    #[cfg(unix)]
    #[test]
    fn archive_repairs_marker_inside_replaced_directory() {
        let root = TempRoot::new();
        let mut zip = espeak_core();
        let TaskInstall::Zip { archive } = &mut zip.install else {
            panic!("expected ZIP task");
        };
        archive.marker.path = "bin/espeak-ng-data/lang/.install-info.json".into();
        let marker = root.0.join(&archive.marker.path);
        write(marker.join("stale"), "old");
        let installation = Installation::begin(&root.0, plan(vec![zip.clone()])).unwrap();
        stage_zip(
            &installation,
            &zip,
            &[("espeak-ng-data/lang/.install-info.json", "archive")],
        );
        installation.mark_staged(&zip).unwrap();
        installation.move_into_place().unwrap();
        assert_eq!(fs::read_to_string(marker).unwrap(), "{\"version\":2}\n");
    }

    #[cfg(unix)]
    #[test]
    fn late_invalid_destination_preserves_earlier_output() {
        let root = TempRoot::new();
        write(root.0.join("bin/first"), "old");
        fs::create_dir_all(root.0.join("blocked")).unwrap();
        let first = raw("bin/first");
        let last = raw("blocked");
        let installation =
            Installation::begin(&root.0, plan(vec![first.clone(), last.clone()])).unwrap();
        for task in [&first, &last] {
            stage_file(&installation, task, "new");
            installation.mark_staged(task).unwrap();
        }
        assert!(installation.move_into_place().is_err());
        assert_eq!(fs::read_to_string(root.0.join("bin/first")).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn archive_entry_conflicting_with_raw_file_is_rejected() {
        let root = TempRoot::new();
        write(root.0.join("bin/espeak-ng-data/phontab"), "old");
        let zip = espeak_core();
        let raw_task = raw("bin/espeak-ng-data/phontab");
        let installation =
            Installation::begin(&root.0, plan(vec![zip.clone(), raw_task.clone()])).unwrap();
        stage_zip(
            &installation,
            &zip,
            &[("espeak-ng-data/phontab", "archive")],
        );
        stage_file(&installation, &raw_task, "raw");
        installation.mark_staged(&zip).unwrap();
        installation.mark_staged(&raw_task).unwrap();
        assert!(installation.move_into_place().is_err());
        assert_eq!(
            fs::read_to_string(root.0.join("bin/espeak-ng-data/phontab")).unwrap(),
            "old"
        );
    }

    #[cfg(unix)]
    #[test]
    fn staged_archive_link_is_rejected_before_any_publication() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let raw_task = raw("bin/existing");
        let zip = espeak_core();
        write(root.0.join("bin/existing"), "old");
        let installation =
            Installation::begin(&root.0, plan(vec![raw_task.clone(), zip.clone()])).unwrap();
        stage_file(&installation, &raw_task, "new");
        stage_zip(&installation, &zip, &[("espeak-ng-data/ok", "ok")]);
        symlink(
            "/outside",
            installation
                .unpack_dir(&zip.install_path)
                .join("espeak-ng-data/link"),
        )
        .unwrap();
        installation.mark_staged(&raw_task).unwrap();
        installation.mark_staged(&zip).unwrap();
        assert!(installation.move_into_place().is_err());
        assert_eq!(
            fs::read_to_string(root.0.join("bin/existing")).unwrap(),
            "old"
        );
    }

    #[test]
    fn archive_with_entries_outside_its_root_dir_is_rejected() {
        let root = TempRoot::new();
        let core = espeak_core();
        let installation = Installation::begin(&root.0, plan(vec![core.clone()])).unwrap();

        stage_zip(
            &installation,
            &core,
            &[("phontab", "contents at the top level")],
        );

        assert!(matches!(
            installation.mark_staged(&core),
            Err(InstallError::ArchiveLayout { .. })
        ));
    }

    #[test]
    fn only_staged_tasks_move_and_unplanned_tasks_are_refused() {
        let root = TempRoot::new();
        let fetched = raw("bin/a");
        let skipped = raw("bin/b");
        let installation =
            Installation::begin(&root.0, plan(vec![fetched.clone(), skipped.clone()])).unwrap();

        assert!(matches!(
            installation.mark_staged(&skipped),
            Err(InstallError::NotStaged { .. })
        ));
        assert!(matches!(
            installation.stage_target(&raw("bin/c")),
            Err(InstallError::UnknownTask { .. })
        ));
        stage_file(&installation, &fetched, "a");
        installation.mark_staged(&fetched).unwrap();
        installation.move_into_place().unwrap();

        assert_eq!(fs::read_to_string(root.0.join("bin/a")).unwrap(), "a");
        assert!(!root.0.join("bin/b").exists());
    }

    #[test]
    fn dropping_an_installation_discards_its_staging() {
        let root = TempRoot::new();
        let task = raw("bin/a");
        let installation = Installation::begin(&root.0, plan(vec![task.clone()])).unwrap();
        stage_file(&installation, &task, "a");

        drop(installation);

        assert_eq!(fs::read_dir(root.0.join(STAGING_DIR)).unwrap().count(), 0);
        assert!(!root.0.join("bin/a").exists());
    }
}
