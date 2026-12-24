//! The outbox and the inbox of `schema.sql` are the tables that `ratatoskr-service-runtime` reads
//! and writes. The crate never applies its definition, so a new revision of it must be copied.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use ratatoskr_service_runtime::SchemaName;
use ratatoskr_vault_persistence::ACKNOWLEDGEMENT_SUBJECT;
use ratatoskr_vault_persistence::test_support::TestDatabase;
use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPool;
use uuid::Uuid;

/// The one addition of Vault: the list of the subjects that it publishes.
const OWN_CONSTRAINT: &str = "constraint outbox.outbox_subject_is_published_here ";

/// The columns, the constraints and the indexes of the two tables in `schema`, without its name.
async fn definition(pool: &PgPool, schema: &str) -> Vec<String> {
    let lines: Vec<String> = sqlx::query_scalar(
        "select format('column %s.%s %s null=%s default=%s identity=%s', table_name, column_name,
                       data_type, is_nullable, column_default, is_identity)
         from information_schema.columns
         where table_schema = $1 and table_name in ('outbox', 'inbox')
         union all
         select format('constraint %s.%s %s', r.relname, c.conname, pg_get_constraintdef(c.oid))
         from pg_constraint c join pg_class r on r.oid = c.conrelid
         join pg_namespace n on n.oid = r.relnamespace
         where n.nspname = $1 and r.relname in ('outbox', 'inbox') and c.contype <> 'n'
         union all
         select indexdef from pg_indexes
         where schemaname = $1 and tablename in ('outbox', 'inbox')
         order by 1",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .expect("the catalogue answers");
    lines
        .into_iter()
        .map(|line| line.replace(&format!("{schema}."), ""))
        .collect()
}

#[tokio::test]
async fn the_schema_holds_the_tables_of_the_runtime_crate() {
    let fixture = TestDatabase::create().await.expect("a database");
    let reference = SchemaName::parse("reference").expect("a schema name");
    sqlx::raw_sql(AssertSqlSafe(format!(
        "create schema {reference}; {}",
        reference.table_definitions()
    )))
    .execute(fixture.pool())
    .await
    .expect("the reference tables are created");

    let mut stored = definition(fixture.pool(), "git_vault").await;
    let with_own = stored.len();
    stored.retain(|line| !line.contains(OWN_CONSTRAINT));
    let wanted = definition(fixture.pool(), "reference").await;
    assert!(wanted.len() > 20, "the reference tables exist: {wanted:?}");
    assert_eq!(stored, wanted);
    assert_eq!(with_own, wanted.len() + 1, "Vault adds one constraint");
    fixture.cleanup().await.expect("cleanup");
}

/// The relay publishes every row, so a subject that the broker refuses must not be stored.
#[tokio::test]
async fn the_outbox_refuses_a_subject_that_vault_does_not_publish() {
    let fixture = TestDatabase::create().await.expect("a database");
    for (subject, allowed) in [
        (ACKNOWLEDGEMENT_SUBJECT, true),
        ("evt.vault.target.state_changed.v1", false),
        ("evt.github.repository.starred.v1", false),
    ] {
        let inserted = sqlx::query(
            "insert into git_vault.outbox (message_id, subject, payload) values ($1, $2, '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(subject)
        .execute(fixture.pool())
        .await;
        assert_eq!(inserted.is_ok(), allowed, "{subject}: {inserted:?}");
    }
    fixture.cleanup().await.expect("cleanup");
}

/// Only a row that the relay gave up counts, because only that one needs a person.
#[tokio::test]
async fn the_undeliverable_count_leaves_out_pending_and_published_rows() {
    let fixture = TestDatabase::create().await.expect("a database");
    for state in ["undeliverable_at", "published_at", "next_attempt_at"] {
        sqlx::query(AssertSqlSafe(format!(
            "insert into git_vault.outbox (message_id, subject, payload, {state})
             values ($1, $2, '{{}}', now())"
        )))
        .bind(Uuid::now_v7())
        .bind(ACKNOWLEDGEMENT_SUBJECT)
        .execute(fixture.pool())
        .await
        .expect("a row");
    }
    let count = fixture.database.undeliverable_messages().await;
    assert_eq!(count.expect("the count"), 1);
    fixture.cleanup().await.expect("cleanup");
}

/// A recorded fact is evidence: nothing may change it or take it away.
#[tokio::test]
async fn an_event_is_append_only_and_of_a_known_type() {
    let fixture = TestDatabase::create().await.expect("a database");
    let insert = "insert into git_vault.events
             (event_id, event_type, aggregate_type, aggregate_id, payload, recorded_at)
         values ($1, $2, 'target', 't', '{}', now())";
    let unknown = sqlx::query(insert)
        .bind(Uuid::now_v7())
        .bind("vault.unknown.thing.v1")
        .execute(fixture.pool())
        .await;
    assert!(unknown.is_err(), "a type outside the list is refused");
    sqlx::query(insert)
        .bind(Uuid::now_v7())
        .bind("vault.target.state_changed.v1")
        .execute(fixture.pool())
        .await
        .expect("a known type");
    for change in [
        "update git_vault.events set aggregate_id = 'other'",
        "delete from git_vault.events",
    ] {
        assert!(
            sqlx::query(change).execute(fixture.pool()).await.is_err(),
            "{change}"
        );
    }
    fixture.cleanup().await.expect("cleanup");
}
