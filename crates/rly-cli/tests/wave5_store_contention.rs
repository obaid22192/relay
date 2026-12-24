//! Every `rly` command opens the store while `rlyd` is writing to it, so opening has to wait for
//! the writer (there is a 5 s busy timeout for that) and not fail with "database is locked".

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rly_core::{SqliteStateStore, StateStore};

const OPENS: usize = 300;

#[test]
fn opening_the_store_while_another_connection_writes_does_not_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("relay.db");
    let writer = SqliteStateStore::open(&db).expect("open the writer");

    let stop = Arc::new(AtomicBool::new(false));
    let writing = std::thread::spawn({
        let stop = stop.clone();
        move || {
            let mut row = 0u64;
            while !stop.load(Ordering::Relaxed) {
                row += 1;
                writer
                    .put_daemon_state("qa", "row", &row.to_string())
                    .expect("write");
                // The lock is free most of the time: a waiting opener gets its turn.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });

    let errors: Vec<String> = (0..OPENS)
        .filter_map(|_| SqliteStateStore::open(&db).err())
        .map(|err| err.to_string())
        .collect();
    stop.store(true, Ordering::Relaxed);
    writing.join().expect("writer");

    assert!(
        errors.is_empty(),
        "{} of {OPENS} opens failed, first: {}",
        errors.len(),
        errors[0]
    );
}
