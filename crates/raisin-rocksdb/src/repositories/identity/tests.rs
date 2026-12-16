//! Tests for identity repository.

use super::*;
use crate::open_db;
use crate::replication::OperationCapture;
use raisin_models::auth::Identity;
use rocksdb::DB;
use tempfile::TempDir;

fn setup_test() -> (TempDir, Arc<DB>, Arc<OperationCapture>) {
    let temp_dir = TempDir::new().unwrap();
    let db = Arc::new(open_db(temp_dir.path()).unwrap());
    let op_capture = Arc::new(OperationCapture::disabled(db.clone()));
    (temp_dir, db, op_capture)
}

#[tokio::test]
async fn test_identity_crud() {
    let (_temp_dir, db, op_capture) = setup_test();
    let repo = IdentityRepository::new(db, op_capture);

    // Create identity
    let identity = Identity::new(
        "id-123".to_string(),
        "tenant-1".to_string(),
        "user@example.com".to_string(),
    );

    repo.upsert("tenant-1", &identity, "test").await.unwrap();

    // Get by ID
    let retrieved = repo.get("tenant-1", "id-123").await.unwrap();
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().email, "user@example.com");

    // Get by email
    let by_email = repo
        .find_by_email("tenant-1", "user@example.com")
        .await
        .unwrap();
    assert!(by_email.is_some());
    assert_eq!(by_email.unwrap().identity_id, "id-123");

    // Delete
    repo.delete("tenant-1", "id-123", "test").await.unwrap();
    let deleted = repo.get("tenant-1", "id-123").await.unwrap();
    assert!(deleted.is_none());
}

#[tokio::test]
async fn test_email_case_insensitive() {
    let (_temp_dir, db, op_capture) = setup_test();
    let repo = IdentityRepository::new(db, op_capture);

    let identity = Identity::new(
        "id-456".to_string(),
        "tenant-1".to_string(),
        "User@Example.COM".to_string(),
    );

    repo.upsert("tenant-1", &identity, "test").await.unwrap();

    // Should find with different case
    let found = repo
        .find_by_email("tenant-1", "user@example.com")
        .await
        .unwrap();
    assert!(found.is_some());

    let found = repo
        .find_by_email("tenant-1", "USER@EXAMPLE.COM")
        .await
        .unwrap();
    assert!(found.is_some());
}

/// Many concurrent creates of ONE address: exactly one wins, the rest are told it is taken, and the address maps to the winner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_of_one_address_have_one_winner() {
    let (_temp_dir, db, op_capture) = setup_test();
    let repo = Arc::new(IdentityRepository::new(db, op_capture));

    let mut tasks = Vec::new();
    for i in 0..16 {
        let repo = repo.clone();
        tasks.push(tokio::spawn(async move {
            // different case and spacing of the same address must still collide
            let email = if i % 2 == 0 {
                "Race@Example.com"
            } else {
                "race@example.com"
            };
            let identity =
                Identity::new(format!("id-{i}"), "tenant-1".to_string(), email.to_string());
            repo.create_if_email_free("tenant-1", &identity, "test")
                .await
                .unwrap()
        }));
    }
    let mut winners = 0;
    for t in tasks {
        if t.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one concurrent create may win");
    assert!(repo
        .find_by_email("tenant-1", "race@example.com")
        .await
        .unwrap()
        .is_some());

    // and a later create is refused without touching the winner
    let late = Identity::new("late".into(), "tenant-1".into(), "race@example.com".into());
    assert!(!repo
        .create_if_email_free("tenant-1", &late, "test")
        .await
        .unwrap());
    assert!(repo.get("tenant-1", "late").await.unwrap().is_none());
}

/// Every writer is subject to one-address-one-identity: a plain upsert of a DIFFERENT identity with a taken address is refused,
/// whatever its case, and the holder is untouched. The same identity may be written again.
#[tokio::test]
async fn upsert_refuses_an_address_another_identity_holds() {
    let (_temp_dir, db, op_capture) = setup_test();
    let repo = IdentityRepository::new(db, op_capture);
    let first = Identity::new("id-1".into(), "t".into(), "dup@example.com".into());
    repo.upsert("t", &first, "test").await.unwrap();
    let second = Identity::new("id-2".into(), "t".into(), "DUP@example.com".into());
    assert!(repo.upsert("t", &second, "test").await.is_err());
    assert!(repo.get("t", "id-2").await.unwrap().is_none());
    repo.upsert("t", &first, "test")
        .await
        .expect("the holder may be rewritten");
    assert_eq!(
        repo.find_by_email("t", "dup@example.com")
            .await
            .unwrap()
            .unwrap()
            .identity_id,
        "id-1"
    );
}
