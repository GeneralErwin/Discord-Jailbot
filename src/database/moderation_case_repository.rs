use anyhow::{Context, bail};
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};

#[derive(Debug, Clone, FromRow)]
pub struct ModerationCase {
    pub id: i64,
    pub target_user_id: String,
    pub moderator_id: String,
    pub action_type: String,
    pub reason: Option<String>,
    pub status: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub related_case_id: Option<i64>,
}

#[derive(Debug, Clone, FromRow)]
pub struct CaseEvent {
    pub event_type: String,
    pub actor_id: Option<String>,
    pub details: String,
    pub created_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct CaseNote {
    pub actor_id: String,
    pub note: String,
    pub created_at: String,
}

pub struct NewCase<'a> {
    pub guild_id: &'a str,
    pub target_user_id: &'a str,
    pub moderator_id: &'a str,
    pub action_type: &'a str,
    pub reason: Option<&'a str>,
    pub status: &'a str,
    pub expires_at: Option<&'a str>,
    pub jail_record_id: Option<i64>,
    pub related_case_id: Option<i64>,
}

pub async fn create(pool: &SqlitePool, input: NewCase<'_>) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    let id = create_in_transaction(&mut tx, input).await?;
    tx.commit()
        .await
        .context("Failed to commit moderation case")?;
    Ok(id)
}

pub(crate) async fn create_in_transaction(
    tx: &mut Transaction<'_, Sqlite>,
    input: NewCase<'_>,
) -> anyhow::Result<i64> {
    let result = sqlx::query(
        "INSERT INTO moderation_cases (
            guild_id, target_user_id, moderator_id, action_type, reason,
            status, expires_at, jail_record_id, related_case_id
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(input.guild_id)
    .bind(input.target_user_id)
    .bind(input.moderator_id)
    .bind(input.action_type)
    .bind(input.reason)
    .bind(input.status)
    .bind(input.expires_at)
    .bind(input.jail_record_id)
    .bind(input.related_case_id)
    .execute(&mut **tx)
    .await
    .context("Failed to create moderation case")?;

    let case_id = result.last_insert_rowid();
    append_event_in_transaction(
        tx,
        case_id,
        Some(input.moderator_id),
        "created",
        input.reason.unwrap_or(""),
    )
    .await?;
    Ok(case_id)
}

pub(crate) async fn append_event_in_transaction(
    tx: &mut Transaction<'_, Sqlite>,
    case_id: i64,
    actor_id: Option<&str>,
    event_type: &str,
    details: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO moderation_case_events (case_id, actor_id, event_type, details)
         VALUES (?, ?, ?, ?)",
    )
    .bind(case_id)
    .bind(actor_id)
    .bind(event_type)
    .bind(details)
    .execute(&mut **tx)
    .await
    .context("Failed to append moderation case event")?;
    Ok(())
}

pub async fn get(
    pool: &SqlitePool,
    guild_id: &str,
    case_id: i64,
) -> anyhow::Result<Option<ModerationCase>> {
    sqlx::query_as::<_, ModerationCase>(
        "SELECT * FROM moderation_cases WHERE guild_id = ? AND id = ?",
    )
    .bind(guild_id)
    .bind(case_id)
    .fetch_optional(pool)
    .await
    .context("Failed to retrieve moderation case")
}

pub async fn member_history(
    pool: &SqlitePool,
    guild_id: &str,
    target_user_id: &str,
    limit: i64,
) -> anyhow::Result<Vec<ModerationCase>> {
    sqlx::query_as::<_, ModerationCase>(
        "SELECT * FROM moderation_cases
         WHERE guild_id = ? AND target_user_id = ?
         ORDER BY created_at DESC, id DESC
         LIMIT ?",
    )
    .bind(guild_id)
    .bind(target_user_id)
    .bind(limit.clamp(1, 25))
    .fetch_all(pool)
    .await
    .context("Failed to retrieve member moderation history")
}

pub async fn events(pool: &SqlitePool, case_id: i64) -> anyhow::Result<Vec<CaseEvent>> {
    sqlx::query_as::<_, CaseEvent>(
        "SELECT event_type, actor_id, details, created_at
         FROM moderation_case_events WHERE case_id = ?
         ORDER BY created_at DESC, id DESC LIMIT 10",
    )
    .bind(case_id)
    .fetch_all(pool)
    .await
    .context("Failed to retrieve moderation case timeline")
}

pub async fn notes(pool: &SqlitePool, case_id: i64) -> anyhow::Result<Vec<CaseNote>> {
    sqlx::query_as::<_, CaseNote>(
        "SELECT actor_id, note, created_at
         FROM moderation_case_notes WHERE case_id = ?
         ORDER BY created_at DESC, id DESC LIMIT 5",
    )
    .bind(case_id)
    .fetch_all(pool)
    .await
    .context("Failed to retrieve moderation case notes")
}

pub async fn add_note(
    pool: &SqlitePool,
    guild_id: &str,
    case_id: i64,
    actor_id: &str,
    note: &str,
) -> anyhow::Result<()> {
    let note = note.trim();
    if note.is_empty() || note.chars().count() > 2_000 {
        bail!("A case note must contain 1 to 2000 characters");
    }

    let mut tx = pool.begin().await?;
    let case_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM moderation_cases WHERE guild_id = ? AND id = ?)",
    )
    .bind(guild_id)
    .bind(case_id)
    .fetch_one(&mut *tx)
    .await
    .context("Failed to validate moderation case")?;
    if !case_exists {
        bail!("No moderation case with that ID exists in this server");
    }

    sqlx::query("INSERT INTO moderation_case_notes (case_id, actor_id, note) VALUES (?, ?, ?)")
        .bind(case_id)
        .bind(actor_id)
        .bind(note)
        .execute(&mut *tx)
        .await
        .context("Failed to save moderation case note")?;
    append_event_in_transaction(
        &mut tx,
        case_id,
        Some(actor_id),
        "note_added",
        "Internal note added",
    )
    .await?;
    tx.commit()
        .await
        .context("Failed to commit moderation case note")?;
    Ok(())
}

pub async fn set_status(
    pool: &SqlitePool,
    case_id: i64,
    status: &str,
    actor_id: &str,
    details: &str,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("UPDATE moderation_cases SET status = ? WHERE id = ?")
        .bind(status)
        .bind(case_id)
        .execute(&mut *tx)
        .await
        .context("Failed to update moderation case status")?;
    if result.rows_affected() != 1 {
        bail!("Moderation case no longer exists");
    }
    append_event_in_transaction(&mut tx, case_id, Some(actor_id), "status_changed", details)
        .await?;
    tx.commit()
        .await
        .context("Failed to commit moderation case update")?;
    Ok(())
}

pub async fn add_event(
    pool: &SqlitePool,
    guild_id: &str,
    case_id: i64,
    actor_id: &str,
    event_type: &str,
    details: &str,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let case_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM moderation_cases WHERE guild_id = ? AND id = ?)",
    )
    .bind(guild_id)
    .bind(case_id)
    .fetch_one(&mut *tx)
    .await
    .context("Failed to validate moderation case")?;
    if !case_exists {
        bail!("No moderation case with that ID exists in this server");
    }

    append_event_in_transaction(&mut tx, case_id, Some(actor_id), event_type, details).await?;
    tx.commit()
        .await
        .context("Failed to commit moderation case event")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{NewCase, add_note, create, get, member_history, notes};
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_pool() -> sqlx::SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn isolates_cases_by_guild_and_records_internal_notes() {
        let pool = test_pool().await;
        sqlx::query(
            "CREATE TABLE moderation_cases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                guild_id TEXT NOT NULL,
                target_user_id TEXT NOT NULL,
                moderator_id TEXT NOT NULL,
                action_type TEXT NOT NULL,
                reason TEXT,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00Z',
                expires_at TEXT,
                jail_record_id INTEGER UNIQUE,
                related_case_id INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE moderation_case_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                case_id INTEGER NOT NULL,
                actor_id TEXT,
                event_type TEXT NOT NULL,
                details TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00Z'
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE moderation_case_notes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                case_id INTEGER NOT NULL,
                actor_id TEXT NOT NULL,
                note TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00Z'
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        let case_id = create(
            &pool,
            NewCase {
                guild_id: "guild-a",
                target_user_id: "member",
                moderator_id: "moderator",
                action_type: "warning",
                reason: Some("reason"),
                status: "completed",
                expires_at: None,
                jail_record_id: None,
                related_case_id: None,
            },
        )
        .await
        .unwrap();

        assert!(get(&pool, "guild-b", case_id).await.unwrap().is_none());
        assert_eq!(
            member_history(&pool, "guild-a", "member", 10)
                .await
                .unwrap()
                .len(),
            1
        );

        add_note(&pool, "guild-a", case_id, "moderator", "  reviewed  ")
            .await
            .unwrap();
        assert_eq!(notes(&pool, case_id).await.unwrap()[0].note, "reviewed");
        assert!(
            add_note(&pool, "guild-a", case_id, "moderator", " ")
                .await
                .is_err()
        );
    }
}
