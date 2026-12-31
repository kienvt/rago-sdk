#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Regression tests for the storage findings of issue #4.

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn s38_a_failed_sqlite_erasure_is_reported_and_leaves_nothing_half_deleted() {
    use rago_core::{DataClassification, Message, Storage};
    use rago_storage::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("x.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store
        .append_message_scoped(
            "s",
            "t",
            Some("u"),
            DataClassification::Level1Public,
            &Message::user("x"),
        )
        .await
        .unwrap();
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER stop BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'locked'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(store.erase_subject("t", "u").await.is_err());
    assert_eq!(store.list_messages("s", 10).await.unwrap().len(), 1);

    sqlx::query("DROP TRIGGER stop")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .erase_subject("t", "u")
            .await
            .unwrap()
            .messages_deleted,
        1
    );
}

/// Run with `TEST_POSTGRES_URL=postgres://… cargo test --features postgres -- --ignored`.
/// The user must be allowed to create databases.
#[cfg(feature = "postgres")]
mod postgres {
    use rago_core::{Message, Storage};
    use rago_storage::{POSTGRES_INIT_SQL, PostgresStore};
    use sqlx::{AssertSqlSafe, PgPool};

    async fn database(name: &str, setup: &str) -> PgPool {
        let base = std::env::var("TEST_POSTGRES_URL").expect("set TEST_POSTGRES_URL");
        let admin = PgPool::connect(&base).await.unwrap();
        for sql in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&admin)
                .await
                .unwrap();
        }
        let options = (*admin.connect_options()).clone().database(name);
        let pool = PgPool::connect_with(options).await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(setup.to_string()))
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    async fn has_table(pool: &PgPool, name: &str) -> bool {
        sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs TEST_POSTGRES_URL"]
    async fn i146_shares_a_database_with_an_app_that_has_its_own_tables_and_migrations() {
        let pool = database(
            "rago_test_shared",
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY); INSERT INTO _sqlx_migrations VALUES (99);
             CREATE TABLE sessions (id UUID PRIMARY KEY)",
        )
        .await;
        for _ in 0..2 {
            let store = PostgresStore::from_pool(pool.clone());
            store.migrate().await.unwrap();
            store
                .append_message("s", &Message::user("x"))
                .await
                .unwrap();
        }
        let store = PostgresStore::from_pool(pool.clone());
        assert_eq!(store.list_messages("s", 10).await.unwrap().len(), 2);
        assert!(has_table(&pool, "rago.messages").await);
        assert!(!has_table(&pool, "public.messages").await);
        let theirs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(theirs, 1);
    }

    #[tokio::test]
    #[ignore = "needs TEST_POSTGRES_URL"]
    async fn i146_databases_from_older_versions_keep_their_tables_and_data() {
        let old = format!(
            "{POSTGRES_INIT_SQL}; INSERT INTO messages (session_id, role, content_json) VALUES ('s', 'user', '[{{\"type\":\"text\",\"text\":\"cũ\"}}]')"
        );
        let pool = database("rago_test_legacy", &old).await;
        let store = PostgresStore::from_pool(pool.clone());
        store.migrate().await.unwrap();
        store
            .append_message("s", &Message::user("mới"))
            .await
            .unwrap();
        let texts: Vec<_> = store
            .list_messages("s", 10)
            .await
            .unwrap()
            .iter()
            .map(Message::text_content)
            .collect();
        assert_eq!(texts, ["cũ", "mới"]);
        assert!(!has_table(&pool, "rago.messages").await);
        store
            .save_session_vault("t", "s", None, b"blob")
            .await
            .unwrap();
        assert_eq!(
            store
                .erase_subject("t", "u")
                .await
                .unwrap()
                .messages_deleted,
            0
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_POSTGRES_URL"]
    async fn sessions_and_runs() {
        let pool = database("rago_test_sessions", "SELECT 1").await;
        let store = PostgresStore::from_pool(pool);
        store.migrate().await.unwrap();
        super::sessions_and_runs::check(&store).await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_POSTGRES_URL"]
    async fn i146_the_schema_can_be_chosen() {
        let pool = database("rago_test_schema", "SELECT 1").await;
        let store = PostgresStore::from_pool(pool.clone())
            .with_schema("bot_data")
            .unwrap();
        // Several instances starting together must not trip over each other.
        let (a, b) = tokio::join!(store.migrate(), store.migrate());
        a.unwrap();
        b.unwrap();
        store
            .append_message("s", &Message::user("x"))
            .await
            .unwrap();
        assert!(has_table(&pool, "bot_data.messages").await);
        for bad in ["", "Có dấu", "a\"; DROP TABLE x", "1a"] {
            assert!(
                PostgresStore::from_pool(pool.clone())
                    .with_schema(bad)
                    .is_err()
            );
        }
    }
}

/// Session lifecycle and run queries, the same for every backend (#132, #147, #148).
mod sessions_and_runs {
    use chrono::{DateTime, Duration, Utc};
    use rago_core::{
        DataClassification, MemoryRecord, Message, RunQuery, RunRecord, Storage, TokenUsage,
    };

    async fn say(
        store: &dyn Storage,
        (tenant, subject, session, run): (&str, Option<&str>, &str, &str),
        text: &str,
        at: DateTime<Utc>,
    ) {
        let mut msg = Message::user(text);
        msg.timestamp = at;
        store
            .append_run_message(
                session,
                tenant,
                subject,
                DataClassification::Level1Public,
                run,
                &msg,
            )
            .await
            .unwrap();
    }

    fn run(id: &str, session: &str, subject: Option<&str>, at: DateTime<Utc>) -> RunRecord {
        RunRecord {
            run_id: id.into(),
            session_id: session.into(),
            tenant_id: "t".into(),
            subject_id: subject.map(Into::into),
            agent_id: format!("agent-{}", &id[..1]),
            model_id: "m".into(),
            status: if id.ends_with('x') {
                "failed"
            } else {
                "completed"
            }
            .into(),
            usage: TokenUsage::default(),
            cost_usd: 0.0,
            duration_ms: 1,
            tools_used: vec![],
            finish_reason: None,
            error_message: None,
            created_at: at,
            updated_at: at,
        }
    }

    pub(super) async fn check(store: &dyn Storage) {
        let now = Utc::now();
        let old = now - Duration::days(40);
        let recent = now - Duration::hours(2);
        say(store, ("t", Some("u"), "s-old", "r1"), "một", old).await;
        say(store, ("t", Some("u"), "s-old", "r1"), "hai", old).await;
        say(store, ("t", Some("u"), "s-new", "r2"), "ba", old).await;
        say(store, ("t", Some("u"), "s-new", "r3x"), "bốn", recent).await;
        say(store, ("t", Some("v"), "s-v", "r4"), "năm", recent).await;
        say(store, ("t", None, "s-none", "p5"), "sáu", old).await;
        say(store, ("t2", Some("u"), "s-t2", "r6"), "bảy", old).await;
        for record in [
            run("r1", "s-old", Some("u"), old),
            run("r2", "s-new", Some("u"), old),
            run("r3x", "s-new", Some("u"), recent),
            run("r4", "s-v", Some("v"), recent),
            run("p5", "s-none", None, now - Duration::days(39)),
        ] {
            store.upsert_run(&record).await.unwrap();
        }
        let memory = MemoryRecord {
            memory_id: "m1".into(),
            tenant_id: "t".into(),
            subject_id: "u".into(),
            agent_id: "a".into(),
            key: "k".into(),
            value: serde_json::json!(1),
            created_at: now,
        };
        store.save_memory(&memory).await.unwrap();
        store
            .save_session_vault("t", "s-old", Some("u"), b"sealed")
            .await
            .unwrap();

        // Messages of one run.
        let texts: Vec<String> = store
            .list_run_messages("t", "r1")
            .await
            .unwrap()
            .iter()
            .map(Message::text_content)
            .collect();
        assert_eq!(texts, ["một", "hai"]);
        assert!(
            store
                .list_run_messages("t2", "r1")
                .await
                .unwrap()
                .is_empty()
        );

        // Listing sessions.
        let list = async |subject: Option<&str>, limit, offset| -> Vec<(String, u64)> {
            store
                .list_sessions("t", subject, limit, offset)
                .await
                .unwrap()
                .into_iter()
                .map(|s| (s.session_id, s.message_count))
                .collect()
        };
        let of_user = store.list_sessions("t", Some("u"), 10, 0).await.unwrap();
        assert_eq!(of_user[0].session_id, "s-new");
        assert_eq!(of_user[1].session_id, "s-old");
        assert!((of_user[0].last_activity_at - recent).num_seconds().abs() < 1);
        assert!((of_user[0].created_at - old).num_seconds().abs() < 1);
        assert_eq!(list(None, 10, 0).await.len(), 4);
        assert_eq!(
            list(None, 2, 0).await,
            [("s-new".into(), 2), ("s-v".into(), 1)]
        );
        assert_eq!(list(Some("u"), 1, 1).await, [("s-old".into(), 2)]);

        // Filtering runs.
        let query = async |query: RunQuery| -> Vec<String> {
            store
                .query_runs("t", &query)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.run_id)
                .collect()
        };
        let all = RunQuery::default;
        assert_eq!(query(all()).await, ["r3x", "r4", "p5", "r1", "r2"]);
        assert_eq!(
            query(RunQuery {
                limit: 2,
                offset: 1,
                ..all()
            })
            .await,
            ["r4", "p5"]
        );
        assert_eq!(
            query(RunQuery {
                status: Some("failed".into()),
                ..all()
            })
            .await,
            ["r3x"]
        );
        assert_eq!(
            query(RunQuery {
                agent_id: Some("agent-p".into()),
                ..all()
            })
            .await,
            ["p5"]
        );
        let user = Some("u".to_string());
        assert_eq!(
            query(RunQuery {
                subject_id: user.clone(),
                ..all()
            })
            .await,
            ["r3x", "r1", "r2"]
        );
        assert_eq!(
            query(RunQuery {
                subject_id: user,
                include_unowned: true,
                ..all()
            })
            .await,
            ["r3x", "p5", "r1", "r2"]
        );
        assert_eq!(
            query(RunQuery {
                created_from: Some(now - Duration::days(1)),
                ..all()
            })
            .await,
            ["r3x", "r4"]
        );
        assert_eq!(
            query(RunQuery {
                created_to: Some(recent),
                ..all()
            })
            .await,
            ["p5", "r1", "r2"],
            "the end of the range is exclusive"
        );
        assert_eq!(
            store.list_runs("t", Some("s-new"), 10).await.unwrap().len(),
            2
        );

        // Deleting one session leaves the rest, and another tenant cannot do it.
        assert!(!store.delete_session("t2", "s-old").await.unwrap());
        assert!(store.delete_session("t", "s-old").await.unwrap());
        assert!(!store.delete_session("t", "s-old").await.unwrap());
        assert!(store.list_messages("s-old", 10).await.unwrap().is_empty());
        assert!(store.get_run("r1").await.unwrap().is_none());
        assert!(store.get_session_owner("s-old").await.unwrap().is_none());
        assert!(
            store
                .load_session_vault("t", "s-old", Some("u"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.list_memories("t", "u", 10).await.unwrap().len(), 1);

        // Retention goes by the last activity, not by the start of the conversation.
        let cutoff = now - Duration::days(30);
        assert_eq!(
            store
                .delete_inactive_sessions(Some("t"), cutoff)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            list(None, 10, 0).await,
            [("s-new".into(), 2), ("s-v".into(), 1)]
        );
        assert_eq!(
            store.delete_inactive_sessions(None, cutoff).await.unwrap(),
            1
        );
        assert!(store.list_messages("s-t2", 10).await.unwrap().is_empty());
        assert_eq!(
            store.delete_inactive_sessions(None, cutoff).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn in_memory() {
        check(&rago_storage::InMemoryStore::new()).await;
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite() {
        let store = rago_storage::SqliteStore::connect("sqlite::memory:")
            .await
            .unwrap();
        check(&store).await;
    }
}
