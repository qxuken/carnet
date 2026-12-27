//! Bucket recovery. The HTTP fixtures exercise outages without credentials.
//! CARNET_TEST_S3 runs the round trips in an isolated test prefix as well.
#![cfg(feature = "s3")]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use carnet_server::Out;
use carnet_server::blobs::{Job, Worker};
use carnet_server::s3::{S3Blobs, S3Config};
use carnet_sync::wire::{self, Carnet, Frame};

/// A small, deterministic sequence of S3 responses including errors that
/// are hard to inject into a shared test bucket.
fn replies(responses: &'static [&'static str]) -> S3Blobs {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = BufReader::new(&mut stream);
            let mut size = 0;
            for line in req.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() { break; }
                if let Some(len) = line.to_lowercase().strip_prefix("content-length: ") {
                    size = len.parse().unwrap();
                }
            }
            req.read_exact(&mut vec![0; size]).unwrap();
            write!(stream, "HTTP/1.1 {response}").unwrap();
        }
    });
    S3Blobs::new(&S3Config { url, region: "us-east-1".into(), key: "test".into(), secret: "test".into(), virtual_host: false, ca: None }).unwrap()
}

const DOWN: &str = "503 Busy\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const FOUND: &str = "200 OK\r\nConnection: close\r\nContent-Length: 1036\r\n\r\n";

fn offer(s3: S3Blobs, room: Option<u64>) -> Vec<Carnet> {
    let mut worker = Worker::new(Box::new(s3));
    let mut result = Vec::new();
    worker.run(Job::Offer { conn: 1, account: b"a".to_vec(), ids: vec![[1; 32]], sizes: vec![1036], room, writable: true }, &mut |out| {
        if let Out::Send(_, bytes) = out && let Ok(Frame::Carnet(c)) = wire::decode(&bytes) {
            result.push(c);
        }
    });
    result
}

#[test]
fn failed_head_cannot_authorize_an_overwrite() {
    let got = offer(replies(&[DOWN]), None);
    assert!(matches!(got.as_slice(), [Carnet::Refused { .. }]), "{got:?}");
}

#[test]
fn failed_listing_cannot_authorize_an_overwrite() {
    let got = offer(replies(&[DOWN]), Some(10_000));
    assert!(matches!(got.as_slice(), [Carnet::Refused { .. }]), "{got:?}");
}

#[test]
fn failed_unmark_cannot_confirm_a_file_still_scheduled_for_deletion() {
    let got = offer(replies(&[FOUND, DOWN]), None);
    assert!(matches!(got.as_slice(), [Carnet::Refused { .. }]), "{got:?}");
}

#[test]
fn batch_delete_catches_errors_inside_a_successful_response() {
    let s3 = replies(&["200 OK\r\nConnection: close\r\n\r\n<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Error><Key>a</Key><Code>InternalError</Code><Message>Retry</Message></Error></DeleteResult>"]);
    assert!(s3.delete_all(&["a".to_string()]).is_err());
}

#[test]
fn a_broken_removal_marker_never_deletes_untracked_files() {
    let Some((s3, cfg)) = common::bucket("broken-removal") else { return };
    let account = b"a";
    let key = s3.key(account, &[1; 32]);
    let prefix = key.strip_suffix(&format!("61/{}", "01".repeat(32))).unwrap();
    s3.put(&key, b"precious").unwrap();
    s3.put(&format!("{prefix}gone/61"), b"").unwrap();
    let mut worker = Worker::new(s3.clone());
    worker.sweep_unowned(|owners| owners);
    let data = s3.get(&key).unwrap();
    common::empty(&s3, &cfg);
    assert_eq!(data.as_deref(), Some(&b"precious"[..]));
}

#[test]
fn only_the_stopped_migration_can_unlock_a_partial_copy() {
    let Some((s3, cfg)) = common::bucket("migration-barrier") else { return };
    s3.begin_migration().unwrap();
    let reopened = S3Blobs::new(&cfg).unwrap();
    assert!(!reopened.served().unwrap());
    assert!(reopened.check_complete().is_err());
    assert!(reopened.serving().is_err());
    reopened.begin_migration().unwrap();
    reopened.finish_migration().unwrap();
    reopened.check_complete().unwrap();
    s3.serving().unwrap();
    assert!(reopened.served().unwrap());
    assert!(reopened.begin_migration().is_err());
    assert!(reopened.finish_migration().is_err());
    assert!(reopened.served().unwrap());
    common::empty(&s3, &cfg);
}

#[test]
fn a_failed_inventory_is_never_a_new_server() {
    let mut s3 = replies(&[DOWN]);
    assert!(carnet_server::blobs::strangers(&mut s3, |_| false).is_err());
}

#[test]
fn a_copy_restored_short_cannot_replace_the_clients_good_copy() {
    let Some((s3, cfg)) = common::bucket("short-restore") else { return };
    let key = s3.key(b"a", &[1; 32]);
    s3.put(&key, b"short").unwrap();
    for room in [None, Some(10_000)] {
        let got = offer(s3.clone(), room);
        assert!(matches!(got.as_slice(), [Carnet::Refused { .. }]), "{got:?}");
    }
    assert_eq!(s3.get(&key).unwrap().unwrap(), b"short");
    common::empty(&s3, &cfg);
}

#[test]
fn a_new_put_after_an_interrupted_sweep_survives_the_next_sweep() {
    let Some((s3, cfg)) = common::bucket("sweep-interruption") else { return };
    let key = s3.key(b"a", &[1; 32]);
    s3.put_mark(b"a", &[1; 32], 1).unwrap();
    let got = offer(s3.clone(), None);
    let [Carnet::BlobLink { url, put: true, .. }] = got.as_slice() else { panic!("missing upload link") };
    let bytes = [77u8; 1036];
    ureq::put(url).header("Content-Type", carnet_server::s3::PUT_TYPE).send(&bytes[..]).unwrap();
    let mut worker = Worker::new(s3.clone());
    worker.sweep(u64::MAX);
    assert_eq!(s3.get(&key).unwrap().unwrap(), bytes);
    common::empty(&s3, &cfg);
}

#[test]
fn a_damaged_bucket_status_blocks_start_and_migration() {
    let Some((s3, cfg)) = common::bucket("torn-claim") else { return };
    let key = format!("{}/served", cfg.url.rsplit('/').next().unwrap());
    s3.put(&key, b"migra").unwrap();
    assert!(s3.check_complete().is_err());
    assert!(s3.serving().is_err());
    assert!(s3.begin_migration().is_err());
    assert!(s3.finish_migration().is_err());
    assert_eq!(s3.get(&key).unwrap().unwrap(), b"migra");
    common::empty(&s3, &cfg);
}

#[test]
fn concurrent_start_and_migration_never_own_the_same_bucket() {
    let Some((s3, cfg)) = common::bucket("claim-race") else { return };
    let start = std::sync::Barrier::new(2);
    let (serving, migrating) = std::thread::scope(|scope| {
        let server = scope.spawn(|| { start.wait(); s3.serving() });
        start.wait();
        let migration = s3.begin_migration();
        (server.join().unwrap(), migration)
    });
    assert_ne!(serving.is_ok(), migrating.is_ok(), "{serving:?} {migrating:?}");
    assert_eq!(s3.served().unwrap(), serving.is_ok());
    assert_eq!(s3.check_complete().is_ok(), serving.is_ok());
    common::empty(&s3, &cfg);
}

#[test]
fn a_marker_for_another_spelling_must_not_delete_a_canonical_object() {
    let Some((mut s3, cfg)) = common::bucket("marker-spelling") else { return };
    let key = s3.key(&[0xaa], &[0xbb; 32]);
    s3.put(&key, b"keep").unwrap();
    let prefix = cfg.url.rsplit('/').next().unwrap();
    s3.put(&format!("{prefix}/drop/AA/{}", "bb".repeat(32)), b"123").unwrap();
    let removed = carnet_server::blobs::Blobs::sweep(&mut s3, 456);
    let data = s3.get(&key).unwrap();
    common::empty(&s3, &cfg);
    assert_eq!(removed, 0);
    assert_eq!(data.as_deref(), Some(&b"keep"[..]));
}
