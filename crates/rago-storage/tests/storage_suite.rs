#![allow(clippy::unwrap_used, clippy::expect_used)]

use chrono::Utc;
use rago_core::{AuditRecord, DataClassification, Message, RunCheckpoint, Storage, TaintLevel};
use rago_storage::{InMemoryStore, MemoryEntry};
use serde_json::json;

#[cfg(feature = "sqlite")]
use rago_storage::SqliteStore;

fn sample_checkpoint(id: &str, tenant: &str, taint: TaintLevel) -> RunCheckpoint {
    RunCheckpoint {
        checkpoint_id: id.to_string(),
        run_id: format!("run-{id}"),
        session_id: "sess-1".to_string(),
        tenant_id: tenant.to_string(),
        subject_id: None,
        agent_id: "agent-alpha".to_string(),
        state_json: json!({
            "turn": 2,
            "pending_tool": "write_file",
            "note": "Tiếng Việt có dấu 🚀"
        }),
        taint,
        data_classification: DataClassification::Level3Confidential,
        created_at: Utc::now(),
    }
}

#[tokio::test]
async fn in_memory_messages_ordering_and_limit() {
    let store = InMemoryStore::new();
    for i in 1..=5 {
        store
            .append_message("sess-a", &Message::user(format!("msg-{i}")))
            .await
            .unwrap();
    }
    let last_two = store.list_messages("sess-a", 2).await.unwrap();
    assert_eq!(last_two.len(), 2);
    assert_eq!(last_two[0].text_content(), "msg-4");
    assert_eq!(last_two[1].text_content(), "msg-5");
    assert!(store.list_messages("missing", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn in_memory_checkpoints_memories_and_audit() {
    let store = InMemoryStore::new();
    let cp = sample_checkpoint("cp-1", "t1", TaintLevel::Untrusted);
    store.save_checkpoint(&cp).await.unwrap();
    let loaded = store.load_checkpoint("cp-1").await.unwrap().unwrap();
    assert_eq!(loaded.taint, TaintLevel::Untrusted);
    assert_eq!(
        loaded.data_classification,
        DataClassification::Level3Confidential
    );
    assert!(store.delete_checkpoint("cp-1").unwrap());
    assert!(store.load_checkpoint("cp-1").await.unwrap().is_none());

    store
        .save_memory(MemoryEntry::new(
            "t1",
            "u1",
            "a1",
            "pref",
            json!({"lang": "vi"}),
        ))
        .unwrap();
    assert_eq!(store.list_memories("t1", "u1").unwrap().len(), 1);

    let audit = AuditRecord::new("t1", "r1", "a1", "tool_exec", "ok");
    store.append_audit(&audit).await.unwrap();
    assert_eq!(store.list_audit_logs().unwrap().len(), 1);
}

#[tokio::test]
async fn in_memory_erase_subject_isolates_tenants_and_other_subjects() {
    let store = InMemoryStore::new();
    store
        .append_message_with_subject("s1", "gov", Some("citizen-1"), &Message::user("bí mật 1"))
        .unwrap();
    store
        .append_message_with_subject("s1", "gov", Some("citizen-2"), &Message::user("bí mật 2"))
        .unwrap();
    store
        .save_checkpoint_with_subject(
            &sample_checkpoint("cp-c1", "gov", TaintLevel::Trusted),
            Some("citizen-1"),
        )
        .unwrap();
    store
        .save_memory(MemoryEntry::new("gov", "citizen-1", "ag", "k", json!(1)))
        .unwrap();
    store
        .save_memory(MemoryEntry::new("gov", "citizen-2", "ag", "k", json!(2)))
        .unwrap();

    let report = store.erase_subject("gov", "citizen-1").await.unwrap();
    assert_eq!(report.messages_deleted, 1);
    assert_eq!(report.checkpoints_deleted, 1);
    assert_eq!(report.memories_deleted, 1);

    // citizen-2 data must remain completely untouched
    let remaining = store.list_messages("s1", 10).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].text_content(), "bí mật 2");
    assert_eq!(store.list_memories("gov", "citizen-2").unwrap().len(), 1);
}

#[cfg(feature = "sqlite")]
mod sqlite_tests {
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn sqlite_file_enables_wal_and_persists_across_drop_and_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("rago_persist.sqlite");

        {
            let store = SqliteStore::connect_file(&db_path).await.unwrap();
            let mode = store.journal_mode().await.unwrap();
            assert_eq!(mode.to_lowercase(), "wal");

            store
                .append_message("s-persist", &Message::user("Xin chào SQLite"))
                .await
                .unwrap();
            store
                .append_message("s-persist", &Message::assistant("Phản hồi bền vững"))
                .await
                .unwrap();
            store
                .save_checkpoint(&sample_checkpoint(
                    "cp-restart",
                    "ministry",
                    TaintLevel::Untrusted,
                ))
                .await
                .unwrap();
            store
                .save_memory(&MemoryEntry::new(
                    "ministry",
                    "user-42",
                    "agent-1",
                    "role",
                    json!("chuyên viên"),
                ))
                .await
                .unwrap();
            store
                .append_audit(&AuditRecord::new(
                    "ministry",
                    "run-cp-restart",
                    "agent-1",
                    "hitl_pause",
                    "paused",
                ))
                .await
                .unwrap();
        } // drop store completely (simulates process exit)

        // Reopen in a fresh SqliteStore instance
        let reopened = SqliteStore::connect_file(&db_path).await.unwrap();
        let msgs = reopened.list_messages("s-persist", 10).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].text_content(), "Xin chào SQLite");
        assert_eq!(msgs[1].text_content(), "Phản hồi bền vững");

        let cp = reopened
            .load_checkpoint("cp-restart")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cp.taint, TaintLevel::Untrusted);
        assert_eq!(
            cp.data_classification,
            DataClassification::Level3Confidential
        );
        assert_eq!(cp.state_json["note"], "Tiếng Việt có dấu 🚀");

        let mems = reopened.list_memories("ministry", "user-42").await.unwrap();
        assert_eq!(mems.len(), 1);
        assert_eq!(mems[0].value, json!("chuyên viên"));

        let audits = reopened.list_audit_logs("ministry").await.unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "hitl_pause");
    }

    #[tokio::test]
    async fn sqlite_checkpoint_upsert_and_delete() {
        let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
        let mut cp = sample_checkpoint("cp-upd", "t1", TaintLevel::Trusted);
        store.save_checkpoint(&cp).await.unwrap();

        cp.taint = TaintLevel::Untrusted;
        cp.state_json = json!({"turn": 5});
        store.save_checkpoint(&cp).await.unwrap();

        let loaded = store.load_checkpoint("cp-upd").await.unwrap().unwrap();
        assert_eq!(loaded.taint, TaintLevel::Untrusted);
        assert_eq!(loaded.state_json["turn"], 5);

        assert!(store.delete_checkpoint("cp-upd").await.unwrap());
        assert!(store.load_checkpoint("cp-upd").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sqlite_list_messages_returns_latest_n_in_chronological_order() {
        let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
        for i in 1..=6 {
            store
                .append_message("s-order", &Message::user(format!("turn-{i}")))
                .await
                .unwrap();
        }
        let msgs = store.list_messages("s-order", 3).await.unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].text_content(), "turn-4");
        assert_eq!(msgs[1].text_content(), "turn-5");
        assert_eq!(msgs[2].text_content(), "turn-6");
    }

    #[tokio::test]
    async fn sqlite_erase_subject_deletes_only_matching_tenant_and_subject() {
        let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
        store
            .append_message_with_subject(
                "sess-x",
                "tenant-vn",
                Some("sub-1"),
                &Message::user("Dữ liệu cá nhân A"),
            )
            .await
            .unwrap();
        store
            .append_message_with_subject(
                "sess-x",
                "tenant-vn",
                Some("sub-2"),
                &Message::user("Dữ liệu cá nhân B"),
            )
            .await
            .unwrap();
        store
            .append_message_with_subject(
                "sess-y",
                "tenant-other",
                Some("sub-1"),
                &Message::user("Dữ liệu tenant khác"),
            )
            .await
            .unwrap();

        store
            .save_checkpoint_with_subject(
                &sample_checkpoint("cp-sub1", "tenant-vn", TaintLevel::Trusted),
                Some("sub-1"),
            )
            .await
            .unwrap();
        store
            .save_memory(&MemoryEntry::new(
                "tenant-vn",
                "sub-1",
                "ag",
                "cccd",
                json!("masked"),
            ))
            .await
            .unwrap();
        store
            .save_memory(&MemoryEntry::new(
                "tenant-vn",
                "sub-2",
                "ag",
                "cccd",
                json!("kept"),
            ))
            .await
            .unwrap();

        let report = store.erase_subject("tenant-vn", "sub-1").await.unwrap();
        assert_eq!(report.messages_deleted, 1);
        assert_eq!(report.checkpoints_deleted, 1);
        assert_eq!(report.memories_deleted, 1);

        // Verify sub-2 and tenant-other remain intact
        let msgs_x = store.list_messages("sess-x", 10).await.unwrap();
        assert_eq!(msgs_x.len(), 1);
        assert_eq!(msgs_x[0].text_content(), "Dữ liệu cá nhân B");

        let msgs_y = store.list_messages("sess-y", 10).await.unwrap();
        assert_eq!(msgs_y.len(), 1);
        assert_eq!(msgs_y[0].text_content(), "Dữ liệu tenant khác");

        assert!(store.load_checkpoint("cp-sub1").await.unwrap().is_none());
        assert_eq!(
            store
                .list_memories("tenant-vn", "sub-2")
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
