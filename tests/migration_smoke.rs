use std::fs;
use std::path::PathBuf;

use translator::TranslatorSession;
use translator::catalog::{MigrationAction, parse_and_validate_catalog};

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("translator-migration-{tag}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn catalog_json(migrations: &str) -> String {
    format!(
        r#"{{
          "formatVersion":6,"generatedAt":1,"dictionaryVersion":1,
          "sources":{{"languageIndexVersion":1,"languageIndexUpdatedAt":1,
                      "dictionaryIndexVersion":1,"dictionaryIndexUpdatedAt":1}},
          "languages":{{}},"packs":{{}},
          "migrations":{migrations}
        }}"#
    )
}

#[test]
fn plan_filters_present_files_and_discard_removes_only_onnx() {
    let dir = unique_dir("discard");
    fs::write(dir.join("a.onnx"), b"x").unwrap();
    fs::write(dir.join("b.onnx"), b"x").unwrap();
    fs::write(dir.join("b.mnn"), b"x").unwrap();
    // c.onnx intentionally absent

    let json = catalog_json(
        r#"[
          {"onnx":"a.onnx","mnn":"a.mnn","quantBits":8,"onnxBytes":1,"mnnBytes":1,"feature":"tts"},
          {"onnx":"b.onnx","mnn":"b.mnn","quantBits":8,"onnxBytes":1,"mnnBytes":1,"feature":"tts"},
          {"onnx":"c.onnx","mnn":"c.mnn","quantBits":8,"onnxBytes":1,"mnnBytes":1,"feature":"tts"}
        ]"#,
    );
    let catalog = parse_and_validate_catalog(&json).unwrap();
    let session = TranslatorSession::from_catalog(
        catalog,
        dir.to_string_lossy().into_owned(),
        translator::cpu::read_cpu_topology().expect("read cpu topology"),
    );

    let jobs = session.plan_migration();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        jobs.iter()
            .find(|job| job.entry.onnx == "a.onnx")
            .unwrap()
            .action,
        MigrationAction::Convert
    );
    assert_eq!(
        jobs.iter()
            .find(|job| job.entry.onnx == "b.onnx")
            .unwrap()
            .action,
        MigrationAction::CleanupOnly
    );

    session.discard_migration(&jobs);
    assert!(!dir.join("a.onnx").exists());
    assert!(!dir.join("b.onnx").exists());
    assert!(dir.join("b.mnn").exists(), "mnn must be left untouched");
    assert!(
        session.plan_migration().is_empty(),
        "nothing left to migrate once sources are gone"
    );

    fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn delete_and_migration_discard_reject_linked_parents_before_mutation() {
    use std::os::unix::fs::symlink;
    use translator::catalog::{DeletePlan, MigrationAction, MigrationEntry, MigrationJob};
    let dir = unique_dir("contained");
    fs::create_dir(dir.join("base")).unwrap();
    fs::create_dir(dir.join("outside")).unwrap();
    fs::write(dir.join("base/keep"), b"keep").unwrap();
    fs::write(dir.join("outside/file"), b"outside").unwrap();
    symlink(dir.join("outside"), dir.join("base/link")).unwrap();
    let catalog = parse_and_validate_catalog(&catalog_json("[]")).unwrap();
    let session = TranslatorSession::from_catalog(
        catalog,
        dir.join("base").to_string_lossy().into_owned(),
        translator::cpu::read_cpu_topology().expect("read cpu topology"),
    );
    session.apply_delete_plan(&DeletePlan {
        file_paths: vec!["keep".into(), "link/file".into()],
        directory_paths: vec![],
    });
    assert!(dir.join("base/keep").exists());
    assert!(dir.join("outside/file").exists());
    let job = |onnx: &str| MigrationJob {
        entry: MigrationEntry {
            onnx: onnx.into(),
            mnn: "model.mnn".into(),
            quant_bits: 8,
            onnx_bytes: 1,
            mnn_bytes: 1,
            feature: "tts".into(),
        },
        action: MigrationAction::Convert,
    };
    session.discard_migration(&[job("keep"), job("link/file")]);
    assert!(dir.join("base/keep").exists());
    assert!(dir.join("outside/file").exists());
    fs::create_dir(dir.join("base/remove-dir")).unwrap();
    fs::write(dir.join("base/remove-dir/file"), b"nested").unwrap();
    session.apply_delete_plan(&DeletePlan {
        file_paths: vec![],
        directory_paths: vec!["keep".into(), "link".into(), "remove-dir".into()],
    });
    assert!(dir.join("base/keep").exists());
    assert!(dir.join("base/link").is_symlink());
    assert!(dir.join("outside/file").exists());
    assert!(!dir.join("base/remove-dir").exists());
    session.apply_delete_plan(&DeletePlan {
        file_paths: vec!["missing".into(), "keep".into()],
        directory_paths: vec![],
    });
    assert!(!dir.join("base/keep").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn commit_rejects_replaced_root_before_mutation() {
    use translator::catalog::{DeletePlan, DownloadPlan, DownloadTask, TaskInstall};
    use translator::install::{InstallError, StageTarget};
    let dir = unique_dir("root-swap");
    let base = dir.join("base");
    fs::create_dir(&base).unwrap();
    fs::write(base.join("old"), b"old").unwrap();
    let catalog = parse_and_validate_catalog(&catalog_json("[]")).unwrap();
    let session = TranslatorSession::from_catalog(
        catalog,
        base.to_string_lossy().into_owned(),
        translator::cpu::read_cpu_topology().expect("read cpu topology"),
    );
    let task = DownloadTask {
        pack_id: "p".into(),
        install_path: "new".into(),
        url: "u".into(),
        size_bytes: 1,
        install: TaskInstall::Raw,
    };
    let installation = session
        .begin_install(DownloadPlan {
            tasks: vec![task.clone()],
            total_size: 1,
            delete_after: DeletePlan {
                file_paths: vec!["old".into()],
                directory_paths: vec![],
            },
        })
        .unwrap();
    let StageTarget::File { path, .. } = installation.stage_target(&task).unwrap() else {
        panic!("expected file")
    };
    fs::write(path, b"new").unwrap();
    installation.mark_staged(&task).unwrap();
    fs::rename(&base, dir.join("original")).unwrap();
    fs::create_dir(&base).unwrap();
    fs::write(base.join("old"), b"replacement").unwrap();
    assert!(matches!(
        session.commit_install(&installation),
        Err(InstallError::InstallRootChanged { .. })
    ));
    assert_eq!(fs::read(dir.join("original/old")).unwrap(), b"old");
    assert_eq!(fs::read(base.join("old")).unwrap(), b"replacement");
    assert!(!base.join("new").exists());
    drop(installation);
    fs::remove_dir_all(dir).unwrap();
}
