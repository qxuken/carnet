//! Restore drills for the actual backup command. All files are disposable.
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use carnet_server::{Sharded, Storage};

fn backup(data: &Path, copy: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carnet-server"))
        .env_clear()
        .arg("backup").arg(copy).arg("--data").arg(data)
        .output().unwrap()
}

#[test]
fn a_mistyped_source_is_not_an_empty_backup() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let copy = dir.path().join("backup");
    assert!(!backup(&missing, &copy).status.success());
    assert!(!missing.exists());
    assert!(!copy.exists());
}

#[test]
fn rejected_backup_destinations_leave_the_live_tree_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let db = Sharded::open(&data).unwrap();
    for files in [true, false] {
        for dest in [data.join("accounts"), data.join("blobs/new/copy")] {
            assert!(db.backup_with(&dest, files).is_err());
        }
    }
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        assert!(db.backup(&alias.join("accounts/copy")).is_err());
    }
    assert!(fs::read_dir(data.join("accounts")).unwrap().next().is_none());
    assert!(!data.join("blobs").exists());
    db.backup(&dir.path().join("outside/fresh")).unwrap();
}

#[test]
fn a_missing_account_or_broken_file_tree_is_not_a_restorable_backup() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    drop(db);
    fs::create_dir(data.join("blobs")).unwrap();
    fs::remove_file(Sharded::account_path(&data, b"a").unwrap()).unwrap();
    let copy = dir.path().join("backup");
    assert!(!backup(&data, &copy).status.success());
    if copy.exists() {
        assert!(Sharded::open(&copy).is_err(), "an interrupted backup cannot start a server");
    }
    assert!(!Sharded::account_path(&data, b"a").unwrap().exists());
}

#[test]
fn a_broken_blob_folder_must_not_be_treated_as_an_empty_one() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let _db = Sharded::open(&data).unwrap();
    fs::write(data.join("blobs"), b"old volume").unwrap();
    let copy = dir.path().join("copy");
    assert!(!backup(&data, &copy).status.success());
    if copy.exists() { assert!(Sharded::open(&copy).is_err()); }
}

#[test]
fn an_existing_destination_cannot_lose_an_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let copy = dir.path().join("older");
    let _db = Sharded::open(&data).unwrap();
    for folder in [&data, &copy] { fs::create_dir_all(folder.join("blobs/01")).unwrap(); }
    fs::write(data.join("blobs/01/image"), b"new").unwrap();
    fs::write(copy.join("blobs/01/image"), b"only copy").unwrap();
    let result = backup(&data, &copy);
    assert_eq!(fs::read(copy.join("blobs/01/image")).unwrap(), b"only copy");
    assert!(!result.status.success());
    assert!(!copy.join("carnet.db").exists());
}

#[test]
fn a_live_backup_restores_history_and_attachment_bytes_without_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let copy = dir.path().join("empty");
    fs::create_dir(&copy).unwrap();
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    db.add_device(b"a", b"phone", [8; 32]).unwrap();
    db.put(b"a", "note", 1, 0, 1, b"version one".to_vec()).unwrap();
    db.put(b"a", "note", 2, 0, 1, b"version two".to_vec()).unwrap();
    let file = Path::new("blobs/61").join("ab".repeat(32));
    fs::create_dir_all(data.join(file.parent().unwrap())).unwrap();
    let original: Vec<_> = (0..=255).cycle().take(131_073).collect::<Vec<u8>>();
    fs::write(data.join(&file), &original).unwrap();
    let result = backup(&data, &copy);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    drop(db);
    fs::rename(&data, dir.path().join("disconnected")).unwrap();
    let restored = Sharded::open(&copy).unwrap();
    let mut records: Vec<_> = restored.spans(b"a", "note").into_iter().map(|s| s.record).collect();
    records.sort();
    assert_eq!(records, [b"version one", b"version two"]);
    assert_eq!(restored.device(b"a", b"phone").unwrap().public, [8; 32]);
    assert_eq!(fs::read(copy.join(file)).unwrap(), original);
}

#[test]
fn startup_never_replaces_a_missing_or_empty_shard() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    drop(db);
    let path = Sharded::account_path(&data, b"a").unwrap();
    for lost in [false, true] {
        if lost { fs::remove_file(&path).unwrap(); } else { fs::write(&path, []).unwrap(); }
        let server = Sharded::open(&data).unwrap();
        assert!(server.take_blobs(b"a").is_err());
        if lost { assert!(!path.exists()); } else { assert_eq!(fs::metadata(&path).unwrap().len(), 0); }
    }
}

#[test]
fn startup_rejects_a_partial_legacy_file_migration() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Sharded::open(root.path()).unwrap();
    db.add_account(b"a", true).unwrap();
    let path = Sharded::account_path(root.path(), b"a").unwrap();
    let sql = rusqlite::Connection::open(path).unwrap();
    sql.execute_batch("INSERT INTO blobs (id,bytes) VALUES (zeroblob(32),x'aa'),(x'01',x'bb');").unwrap();
    assert!(db.take_blobs(b"a").is_err());
    assert_eq!(sql.query_row("SELECT count(*) FROM blobs", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
}

#[test]
fn a_failed_account_write_does_not_leave_an_unopenable_catalog_entry() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Sharded::open(root.path()).unwrap();
    let path = Sharded::account_path(root.path(), b"a").unwrap();
    fs::create_dir(&path).unwrap();
    assert!(db.add_account(b"a", true).is_err());
    assert_eq!(db.accounts(), 0);
    fs::remove_dir(path).unwrap();
    db.add_account(b"a", true).unwrap();
    assert_eq!(db.accounts(), 1);
}

#[test]
fn a_missing_catalog_beside_restored_accounts_is_not_a_first_start() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Sharded::open(root.path()).unwrap();
    db.add_account(b"a", true).unwrap();
    drop(db);
    let catalog = Sharded::directory_path(root.path());
    fs::remove_file(&catalog).unwrap();
    assert!(Sharded::open(root.path()).is_err());
    assert!(!catalog.exists());
}

#[tokio::test]
async fn restoring_password_records_without_the_sign_in_key_refuses_startup() {
    use carnet_server::{server, storage::PasswordSlot};
    let root = tempfile::tempdir().unwrap();
    let data = root.path().to_path_buf();
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"one", true).unwrap();
    db.set_password(b"one", PasswordSlot {
        id: "one@example.org".into(), record: vec![1; 40], public: [2; 32], wrapped: vec![3; 20], card: vec![4],
    }).unwrap();
    drop(db);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = server::Config {
        data: data.clone(), origin: format!("http://{}", listener.local_addr().unwrap()),
        compact_after: server::COMPACT_AFTER, web: None, trusted: Vec::new(), client_header: Default::default(), tls: None,
    };
    let host = server::Host { passwords: true, ..Default::default() };
    let result = server::serve_hosted(config, listener, None, host, async {}).await;
    assert!(!data.join("opaque.key").exists(), "a new key cannot unlock the restored records");
    assert!(result.unwrap_err().to_string().contains("opaque.key"));
}

#[test]
fn a_catalog_read_failure_cannot_issue_an_owner_invite() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Sharded::open(root.path()).unwrap();
    db.add_account(b"one", true).unwrap();
    let sql = rusqlite::Connection::open(Sharded::directory_path(root.path())).unwrap();
    sql.execute_batch("ALTER TABLE accounts RENAME TO missing").unwrap();
    assert!(carnet_server::server::new_invite(&mut db).is_err());
    assert!(db.invites().is_empty());
}

#[test]
fn a_damaged_device_or_feed_does_not_look_like_a_removed_device_or_an_empty_sync() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Sharded::open(root.path()).unwrap();
    db.add_account(b"a", true).unwrap();
    db.add_device(b"a", b"tablet", [9; 32]).unwrap();
    db.put(b"a", "room", 1, 0, 1, b"important".to_vec()).unwrap();
    let sql = rusqlite::Connection::open(Sharded::account_path(root.path(), b"a").unwrap()).unwrap();
    sql.execute_batch("UPDATE devices SET public = x'01'; ALTER TABLE records RENAME TO missing").unwrap();
    assert!(db.checked_device(b"a", b"tablet").is_err());
    assert!(db.login_feed(b"a", b"tablet", 0).is_err());
}

fn verify(copy: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carnet-server")).env_clear()
        .arg("verify-backup").arg(copy).output().unwrap()
}

fn archive(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let data = root.join("source");
    let copy = root.join("backup");
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    db.put(b"a", "room", 1, 0, 1, b"kept words".to_vec()).unwrap();
    let files = carnet_server::blobs::BlobFiles::open(&data).unwrap();
    files.keep(b"a", &[7; 32], b"receipt").unwrap();
    let result = backup(&data, &copy);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    (copy, Path::new("blobs/61").join("07".repeat(32)))
}

#[test]
fn verify_backup_works_without_the_original_and_does_not_activate_it() {
    let root = tempfile::tempdir().unwrap();
    let (copy, _) = archive(root.path());
    fs::remove_dir_all(root.path().join("source")).unwrap();
    for _ in 0..2 {
        let result = verify(&copy);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }
    let mut db = Sharded::open(&copy).unwrap();
    db.put(b"a", "room", 1, 1, 2, b"new".to_vec()).unwrap();
    drop(db);
    assert_eq!(Sharded::open(&copy).unwrap().spans(b"a", "room").len(), 2);
    assert!(!verify(&copy).status.success(), "this is now live data");
}

#[test]
fn backup_corruption_blocks_reuse_migration_and_startup_even_for_valid_sqlite() {
    for damage in ["same length", "absent", "valid sqlite", "unexpected", "manifest", "wal"] {
        let root = tempfile::tempdir().unwrap();
        let (copy, file) = archive(root.path());
        match damage {
            "same length" => fs::write(copy.join(file), b"recxipt").unwrap(),
            "absent" => fs::remove_file(copy.join(file)).unwrap(),
            "valid sqlite" => {
                let db = rusqlite::Connection::open(Sharded::account_path(&copy, b"a").unwrap()).unwrap();
                db.execute("UPDATE records SET bytes = ?1", [b"lost words".as_slice()]).unwrap();
                assert_eq!(db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
            }
            "unexpected" => fs::write(copy.join("blobs/61/extra"), b"added").unwrap(),
            "manifest" => fs::write(copy.join("backup-checks/manifest.json"), b"{}").unwrap(),
            "wal" => fs::write(copy.join("carnet.db-wal"), b"unexpected").unwrap(),
            _ => unreachable!(),
        }
        assert!(!backup(&copy, &root.path().join("copy")).status.success(), "{damage}");
        assert!(carnet_server::sqlite::Locked::open(&copy).is_err(), "{damage}");
        assert!(Sharded::open(&copy).is_err(), "{damage}");
        assert!(!verify(&copy).status.success(), "{damage}");
    }
}

#[test]
fn backup_refuses_a_previously_acknowledged_attachment_damaged_on_the_server() {
    for missing in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let (_, file) = archive(root.path());
        let data = root.path().join("source");
        if missing { fs::remove_file(data.join(file)).unwrap(); }
        else { fs::write(data.join(file), b"recxipt").unwrap(); }
        let dest = root.path().join("second");
        assert!(!backup(&data, &dest).status.success(), "missing = {missing}");
        assert!(dest.join("INCOMPLETE-BACKUP").exists());
    }
}

#[test]
fn records_only_backup_reports_external_attachments() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let copy = root.path().join("backup");
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    db.backup_with(&copy, false).unwrap();
    let result = verify(&copy);
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("bucket"));
}

#[test]
fn a_partial_sqlite_schema_cannot_be_certified_or_recreated_as_empty() {
    for (catalog, table) in [(false, "records"), (false, "bases"), (true, "passwords")] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let mut db = Sharded::open(&data).unwrap();
        db.add_account(b"a", true).unwrap();
        db.put(b"a", "note", 1, 0, 1, b"only copy".to_vec()).unwrap();
        drop(db);
        fs::create_dir(data.join("blobs")).unwrap();
        let path = if catalog { Sharded::directory_path(&data) } else { Sharded::account_path(&data, b"a").unwrap() };
        let sql = rusqlite::Connection::open(&path).unwrap();
        sql.execute_batch(&format!("ALTER TABLE {table} RENAME TO preserved")).unwrap();
        assert_eq!(sql.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
        drop(sql);
        let copy = root.path().join("copy");
        assert!(!backup(&data, &copy).status.success(), "missing {table}");
        assert!(!verify(&copy).status.success());
        assert!(Sharded::open(&data).and_then(|db| db.take_blobs(b"a")).is_err());
        let sql = rusqlite::Connection::open(&path).unwrap();
        assert!(sql.prepare(&format!("SELECT * FROM {table}")).is_err());
        if table == "records" {
            assert_eq!(sql.query_row("SELECT bytes FROM preserved", [], |r| r.get::<_, Vec<u8>>(0)).unwrap(), b"only copy");
        }
    }
}

#[test]
fn a_valid_but_incomplete_catalog_cannot_hide_a_shard_from_backup() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("source");
    let mut db = Sharded::open(&data).unwrap();
    db.add_account(b"a", true).unwrap();
    db.put(b"a", "note", 1, 0, 1, b"only copy".to_vec()).unwrap();
    drop(db);
    let sql = rusqlite::Connection::open(Sharded::directory_path(&data)).unwrap();
    sql.execute("DELETE FROM accounts", []).unwrap();
    drop(sql);
    assert!(!backup(&data, &root.path().join("backup")).status.success());
    assert!(Sharded::account_path(&data, b"a").unwrap().exists());
}

#[test]
fn current_schema_must_not_recreate_missing_tables_or_columns_or_certify_lost_records() {
    for (catalog, damage) in [
        (false, "DROP TABLE records"),
        (false, "DROP TABLE records; PRAGMA user_version = 0"),
        (false, "DROP TABLE bases"),
        (false, "ALTER TABLE records DROP COLUMN span_start"),
        (false, "ALTER TABLE meta DROP COLUMN epoch"),
        (false, "ALTER TABLE bases DROP COLUMN vv"),
        (true, "DROP TABLE passwords"),
        (true, "ALTER TABLE accounts DROP COLUMN owner"),
    ] {
        let root = tempfile::tempdir().unwrap();
        archive(root.path());
        let data = root.path().join("source");
        let path = if catalog { Sharded::directory_path(&data) } else { Sharded::account_path(&data, b"a").unwrap() };
        rusqlite::Connection::open(path).unwrap().execute_batch(damage).unwrap();
        assert!(!backup(&data, &root.path().join("second")).status.success(), "{damage}");
        if catalog {
            assert!(Sharded::open(&data).is_err());
        } else {
            assert!(Sharded::open(&data).unwrap().take_blobs(b"a").is_err(), "{damage}");
        }
    }
}

#[test]
fn a_valid_sqlite_file_with_inconsistent_room_counters_cannot_be_certified() {
    for damage in [
        "UPDATE rooms SET records = 0",
        "UPDATE meta SET rooms = 0",
        "UPDATE meta SET seq = 0",
        "DROP TRIGGER records_out",
        "DROP TRIGGER records_out; CREATE TRIGGER records_out AFTER DELETE ON records BEGIN SELECT 1; END;",
    ] {
        let root = tempfile::tempdir().unwrap();
        archive(root.path());
        let data = root.path().join("source");
        let path = Sharded::account_path(&data, b"a").unwrap();
        rusqlite::Connection::open(path).unwrap().execute_batch(damage).unwrap();
        assert!(!backup(&data, &root.path().join("second")).status.success(), "{damage}");
        let source = carnet_server::sqlite::Locked::open(&data).unwrap();
        assert!(source.rows(b"a").is_err(), "migration accepted {damage}");
    }
}

#[test]
fn a_snapshot_must_cover_the_history_set_aside_for_it() {
    let root = tempfile::tempdir().unwrap();
    archive(root.path());
    let data = root.path().join("source");
    let mut db = Sharded::open(&data).unwrap();
    for now in [100, 90] {
        db.set_base(b"a", "room", vec![(1, 1)], b"snapshot".to_vec(), b"device", now).unwrap();
    }
    db.backup(&root.path().join("chain")).unwrap();
    // After a clock correction the intermediate snapshot can expire
    // before the record it replaced. The latest base is now permanent.
    db.purge(95).unwrap();
    assert!(!db.roll_back(b"a", "room").unwrap());
    db.backup(&root.path().join("purged")).unwrap();
    drop(db);
    let path = Sharded::account_path(&data, b"a").unwrap();
    rusqlite::Connection::open(path).unwrap().execute_batch("DELETE FROM bases").unwrap();
    assert!(!backup(&data, &root.path().join("lost")).status.success());
    let source = carnet_server::sqlite::Locked::open(&data).unwrap();
    assert!(source.rows(b"a").is_err());
}

#[test]
fn a_backup_from_before_room_counters_keeps_its_history_through_upgrade() {
    let root = tempfile::tempdir().unwrap();
    archive(root.path());
    let data = root.path().join("source");
    let path = Sharded::account_path(&data, b"a").unwrap();
    rusqlite::Connection::open(path).unwrap().execute_batch(
        "DROP TRIGGER records_in; DROP TRIGGER records_out; DROP TRIGGER records_back; DROP TRIGGER records_aside;
         DROP TRIGGER bases_in; DROP TRIGGER bases_out; DROP TRIGGER bases_back; DROP TRIGGER bases_aside;
         DROP TABLE rooms; ALTER TABLE meta DROP COLUMN rooms; PRAGMA user_version = 8;"
    ).unwrap();
    let copy = root.path().join("older");
    assert!(backup(&data, &copy).status.success());
    assert!(verify(&copy).status.success());
    let db = Sharded::open(&copy).unwrap();
    assert_eq!(db.spans(b"a", "room")[0].record, b"kept words");
    assert_eq!(db.room_count(b"a"), 1);
}

#[test]
fn a_records_only_archive_needs_a_bucket_before_activation() {
    let root = tempfile::tempdir().unwrap();
    let db = Sharded::open(&root.path().join("source")).unwrap();
    let copy = root.path().join("backup");
    db.backup_with(&copy, false).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_carnet-server")).env_clear()
        .arg("invite").arg("--data").arg(&copy).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("bucket"));
    assert!(verify(&copy).status.success(), "failed activation leaves the backup intact");
}

#[test]
fn an_unwritable_checksum_never_leaves_unchecked_upload_bytes() {
    let root = tempfile::tempdir().unwrap();
    let files = carnet_server::blobs::BlobFiles::open(root.path()).unwrap();
    let path = files.path(b"a", &[8; 32]);
    fs::create_dir_all(path.with_extension("sha256")).unwrap();
    assert!(files.keep(b"a", &[8; 32], b"important bytes").is_err());
    assert!(!path.exists());
}
