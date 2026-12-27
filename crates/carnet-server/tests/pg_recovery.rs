//! Real PostgreSQL failure drills. Each test uses a private schema under
//! CARNET_TEST_POSTGRES, never the application's tables.
#![cfg(feature = "postgres")]

mod common;

use carnet_server::Storage;
use carnet_server::postgres::Postgres;
use common::{database, sql};

/// Wait until our test's session has actually released its locks.
fn disconnect(url: &str, name: &str) {
    let mut admin = postgres::Client::connect(url, postgres::NoTls).unwrap();
    let pid: i32 = admin
        .query_one("SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND application_name = $1", &[&name])
        .unwrap()
        .get(0);
    assert!(admin.query_one("SELECT pg_terminate_backend($1)", &[&pid]).unwrap().get::<_, bool>(0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while admin.query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&pid]).unwrap().is_some() {
        assert!(std::time::Instant::now() < deadline, "test session still active");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn a_partial_restore_cannot_be_opened_as_a_working_database() {
    let Some((url, _schema)) = database("incomplete_restore") else { return };
    let mut pg = Postgres::target(&url).unwrap();
    pg.add_account(b"a", true).unwrap();
    pg.put(b"a", "trip", 1, 0, 1, vec![4; 129]).unwrap();
    let original = pg.rows(b"a").unwrap();
    // A dump restored without all the post-data objects can lack the
    // trigger that counts each new record toward the room's live data.
    sql(&url, "ALTER TABLE records DISABLE TRIGGER records_in").unwrap();
    assert!(Postgres::open(&url).is_err());
    assert!(!pg.served().unwrap());
    sql(&url, "ALTER TABLE records ENABLE TRIGGER records_in").unwrap();
    assert_eq!(Postgres::target(&url).unwrap().rows(b"a").unwrap(), original);
    sql(&url, "DROP TABLE removed").unwrap();
    assert!(Postgres::open(&url).is_err());
    assert!(!pg.served().unwrap());
}

#[test]
fn an_invalid_schema_version_is_refused_without_a_panic() {
    let Some((url, _schema)) = database("invalid_version") else { return };
    let pg = Postgres::target(&url).unwrap();
    sql(&url, "UPDATE carnet_schema SET version = -1").unwrap();
    assert!(Postgres::open(&url).is_err());
    assert!(!pg.served().unwrap());
}

#[test]
fn a_rollback_waiting_for_a_purge_cannot_delete_the_last_snapshot() {
    let Some((url, _schema)) = database("purge") else { return };
    let mut pg = Postgres::open(&url).unwrap();
    pg.add_account(b"a", true).unwrap();
    pg.put(b"a", "trip", 1, 0, 1, vec![7; 32]).unwrap();
    pg.set_base(b"a", "trip", vec![(1, 1)], vec![4; 80], b"d", 100).unwrap();
    // Hold the account lock and wait for rollback to queue behind it.
    // Expire the shelf before the waiting transaction can write.
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut tx = admin.transaction().unwrap();
    tx.batch_execute("SELECT 1 FROM accounts FOR UPDATE").unwrap();
    let pending = std::thread::spawn(move || pg.roll_back(b"a", "trip"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !tx
        .query_one("SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND transactionid = pg_current_xact_id()::xid)", &[])
        .unwrap()
        .get::<_, bool>(0)
    {
        assert!(std::time::Instant::now() < deadline, "rollback never queued");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    tx.batch_execute("UPDATE bases SET undoable = FALSE; DELETE FROM records WHERE shelved_by > 0").unwrap();
    tx.commit().unwrap();
    assert!(!pending.join().unwrap().unwrap());
    let reopened = Postgres::open(&url).unwrap();
    assert_eq!(reopened.base(b"a", "trip").unwrap().record, vec![4; 80]);
}

#[test]
fn only_the_current_migration_can_publish_a_database_after_a_disconnect() {
    let Some((url, _schema)) = database("lost_migration") else { return };
    let name = format!("carnet_migrating_{}", std::process::id());
    let old = Postgres::target(&format!("{url}&application_name={name}")).unwrap();
    let next = Postgres::target(&url).unwrap();
    old.begin_migration().unwrap();
    assert!(next.begin_migration().is_err());
    assert!(Postgres::open(&url).is_err());
    assert!(next.finish_migration().is_err());
    // Lose only our own migration session. Its marker must survive and
    // the server must still refuse this now-unlocked database.
    disconnect(&url, &name);
    assert!(Postgres::open(&url).is_err());
    next.begin_migration().unwrap();
    assert!(old.finish_migration().is_err());
    assert!(old.finish_migration().is_err(), "do not reconnect as the new owner");
    assert!(Postgres::open(&url).is_err());
    next.finish_migration().unwrap();
    Postgres::open(&url).unwrap();
    assert!(next.begin_migration().is_err(), "a server started before this second migration");
}

#[test]
fn a_failed_query_during_verification_never_means_zero_rows() {
    let Some((url, _schema)) = database("verify_rows") else { return };
    let pg = Postgres::target(&url).unwrap();
    assert_eq!(pg.checked_accounts().unwrap(), 0);
    assert!(!pg.has_passwords().unwrap());
    sql(&url, "INSERT INTO invites VALUES ('a', FALSE, 1)").unwrap();
    assert!(pg.checked_invites().is_err());
    sql(&url, "ALTER TABLE accounts RENAME TO missing_accounts; ALTER TABLE passwords RENAME TO missing_passwords").unwrap();
    assert!(pg.checked_accounts().is_err());
    assert!(pg.has_passwords().is_err());
}

#[test]
fn an_old_server_cannot_resume_writes_into_an_interrupted_restore() {
    let Some((url, _schema)) = database("reconnect_after_restore") else { return };
    let name = format!("carnet_before_restore_{}", std::process::id());
    let mut old = Postgres::open(&format!("{url}&application_name={name}")).unwrap();
    disconnect(&url, &name);
    sql(&url, "DELETE FROM opened; INSERT INTO opened VALUES (1, 'migrating')").unwrap();
    // The initial attempt can observe only the connection loss. Retrying
    // must respect the restored database's own marker too.
    for _ in 0..3 {
        assert!(old.add_account(b"new", true).is_err());
    }
    assert!(Postgres::target(&url).unwrap().account_ids().unwrap().is_empty());
}

#[test]
fn login_outages_never_sign_out_a_paired_device_or_advance_past_missing_rooms() {
    use carnet_server::{Hub, Out};
    use carnet_sync::crypto::{DeviceKey, login_message};
    use carnet_sync::wire::{self, Carnet, Frame};
    use common::{ORIGIN, Seeded};

    let Some((url, _schema)) = database("login_outage") else { return };
    let mut pg = Postgres::open(&url).unwrap();
    let mut rng = Seeded(15);
    let key = DeviceKey::generate(&mut rng);
    pg.add_account(b"a", true).unwrap();
    pg.add_device(b"a", b"d", key.public()).unwrap();
    pg.put(b"a", "trip", 1, 0, 1, vec![7; 32]).unwrap();
    let mut hub = Hub::new(ORIGIN, Box::new(pg) as Box<dyn Storage>);
    let mut login = |conn| {
        let nonce = hub
            .connect(conn, &mut rng)
            .iter()
            .find_map(|o| match o {
                Out::Send(_, bytes) => match wire::decode(bytes).ok()? {
                    Frame::Carnet(Carnet::Challenge { nonce, .. }) => Some(nonce),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        let signature = key.sign(&login_message(ORIGIN, b"a", b"d", &nonce));
        let hello = Frame::Carnet(Carnet::Hello { account: b"a".to_vec(), device: b"d".to_vec(), signature, since: 0 });
        let reply = hub.receive(conn, &wire::encode(&hello), &mut rng);
        let closed = reply.contains(&Out::Close(conn));
        let messages = reply
            .into_iter()
            .filter_map(|o| match o {
                Out::Send(_, bytes) => match wire::decode(&bytes).ok()? {
                    Frame::Carnet(frame) => Some(frame),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        (closed, messages)
    };
    for (i, table) in ["devices", "records", "rekeys"].into_iter().enumerate() {
        sql(&url, &format!("ALTER TABLE {table} RENAME TO missing")).unwrap();
        let (closed, reply) = login(i as u64 + 1);
        assert!(closed && reply.is_empty(), "{table}: {reply:?}");
        sql(&url, &format!("ALTER TABLE missing RENAME TO {table}")).unwrap();
    }
    let (closed, retry) = login(4);
    assert!(!closed);
    assert!(retry.iter().any(|m| matches!(m, Carnet::Welcome { seq: 1 })));
    assert!(retry.iter().any(|m| matches!(m, Carnet::Changed { rooms } if rooms == &[("trip".into(), 1)])));
}
