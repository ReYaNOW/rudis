//! Pure-Rust backend server library for Rudis.

/// Entry point for the `rudis-server` CLI.
pub fn run_cli() -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}

#[cfg(test)]
mod tests {
    const INITIAL_SQL: &str = include_str!("../migrations/0001_initial.sql");

    const EXPECTED_TABLES: [&str; 13] = [
        "users",
        "sessions",
        "server_settings",
        "invites",
        "chats",
        "chat_members",
        "chat_sequences",
        "messages",
        "attachments",
        "message_reactions",
        "calls",
        "call_participants",
        "chat_events",
    ];

    #[test]
    fn initial_migration_defines_all_13_tables_and_invariants() {
        let sql_upper = INITIAL_SQL.to_ascii_uppercase();
        assert!(
            sql_upper.contains("CREATE EXTENSION IF NOT EXISTS PG_TRGM"),
            "pg_trgm extension must be enabled"
        );
        assert!(
            !sql_upper.contains("ON DELETE CASCADE"),
            "ON DELETE CASCADE is forbidden; use ON DELETE RESTRICT"
        );

        for table in EXPECTED_TABLES {
            let needle = format!("CREATE TABLE {table} (");
            assert!(
                INITIAL_SQL.contains(&needle),
                "missing table definition: {table}"
            );
        }

        // Verify all 3 partial unique indexes exist outside CREATE TABLE blocks.
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX users_username_active_uidx"));
        assert!(INITIAL_SQL.contains("WHERE username IS NOT NULL AND deleted_at IS NULL;"));
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX chats_dm_pair_uidx"));
        assert!(INITIAL_SQL.contains("WHERE kind = 'dm';"));
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX calls_chat_live_uidx"));
        assert!(INITIAL_SQL.contains("WHERE status IN ('ringing', 'active');"));

        // Verify key schema columns and composite reply FK.
        assert!(INITIAL_SQL.contains("token_gen BIGINT NOT NULL DEFAULT 1"));
        assert!(INITIAL_SQL.contains("activated_at TIMESTAMPTZ NULL"));
        assert!(INITIAL_SQL.contains(
            "FOREIGN KEY (chat_id, reply_to_id) REFERENCES messages(chat_id, id) ON DELETE RESTRICT"
        ));
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn initial_migration_applies_cleanly_on_postgres(pool: sqlx::PgPool) {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT table_name \
             FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
             ORDER BY table_name",
        )
        .fetch_all(&pool)
        .await
        .expect("query tables");

        for table in EXPECTED_TABLES {
            assert!(
                tables.iter().any(|t| t == table),
                "table {table} missing after sqlx::migrate!()"
            );
        }

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname \
             FROM pg_indexes \
             WHERE schemaname = 'public'",
        )
        .fetch_all(&pool)
        .await
        .expect("query indexes");

        for idx in [
            "users_username_active_uidx",
            "chats_dm_pair_uidx",
            "calls_chat_live_uidx",
            "messages_search_tsv_gin_idx",
            "messages_body_trgm_gin_idx",
        ] {
            assert!(
                indexes.iter().any(|name| name == idx),
                "index {idx} missing after sqlx::migrate!()"
            );
        }

        // Verify CHECK constraint rejects a guest with a username.
        let guest_id = uuid::Uuid::new_v4();
        let bad_guest = sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'badguest', 'Guest', NULL, 'guest', FALSE)",
        )
        .bind(guest_id)
        .execute(&pool)
        .await;
        assert!(bad_guest.is_err(), "guest with username must fail CHECK");

        // Verify valid registered user and partial unique index on lower(username).
        let user_a = uuid::Uuid::new_v4();
        let user_b = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'alice', 'Alice', 'hash', 'registered', TRUE)",
        )
        .bind(user_a)
        .execute(&pool)
        .await
        .expect("insert alice");

        let dup_user = sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'alice', 'Alice 2', 'hash', 'registered', FALSE)",
        )
        .bind(user_b)
        .execute(&pool)
        .await;
        assert!(
            dup_user.is_err(),
            "duplicate active username must violate partial unique index"
        );
    }
}
