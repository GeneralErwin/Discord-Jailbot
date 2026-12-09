use anyhow::Context;
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, FromRow)]
pub struct OutboxChange {
    pub guild_id: String,
    pub base_revision: i64,
    pub base_config_json: String,
    pub config_json: String,
    pub change_seq: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct WebsiteGuild {
    pub guild_id: String,
}

const DEFAULT_CONFIG: &str = r#"{"prisonerRoleId":null,"moderatorRoleId":null,"jailChannelId":null,"logsChannelId":null,"autoReleaseEnabled":true,"quarantineEnabled":false,"quarantineModules":{"dangerous_role_add":true,"dangerous_role_remove":true,"role_permission_escalation":true,"channel_permission_escalation":true,"jailed_role_changes":true,"channel_deletion":true,"webhook_raid":true}}"#;

pub async fn list_outbox(pool: &SqlitePool) -> anyhow::Result<Vec<OutboxChange>> {
    sqlx::query_as::<_, OutboxChange>(
        "SELECT guild_id, base_revision, base_config_json, config_json, change_seq
         FROM control_plane_outbox ORDER BY queued_at ASC LIMIT 100",
    )
    .fetch_all(pool)
    .await
    .context("Failed to read website configuration outbox")
}

pub async fn get_outbox(pool: &SqlitePool, guild_id: &str) -> anyhow::Result<Option<OutboxChange>> {
    sqlx::query_as::<_, OutboxChange>(
        "SELECT guild_id, base_revision, base_config_json, config_json, change_seq
         FROM control_plane_outbox WHERE guild_id = ?",
    )
    .bind(guild_id)
    .fetch_optional(pool)
    .await
    .context("Failed to read pending website configuration")
}

/// Records a successful compare-and-set. If another local setting changed
/// while the HTTP request was in flight, keep its newer outbox row and rebase
/// it on the revision that just committed.
pub async fn complete_outbox(
    pool: &SqlitePool,
    change: &OutboxChange,
    revision: i64,
    central_config: &Value,
) -> anyhow::Result<()> {
    let config_json = serde_json::to_string(central_config)?;
    let now = now_string();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO control_plane_state
            (guild_id, applied_revision, last_config_json, last_sync_at, last_error, applying_remote)
         VALUES (?, ?, ?, ?, NULL, 0)
         ON CONFLICT(guild_id) DO UPDATE SET
            applied_revision = excluded.applied_revision,
            last_config_json = excluded.last_config_json,
            last_sync_at = excluded.last_sync_at,
            last_error = NULL",
    )
    .bind(&change.guild_id)
    .bind(revision)
    .bind(&config_json)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM control_plane_outbox WHERE guild_id = ? AND change_seq = ?")
        .bind(&change.guild_id)
        .bind(change.change_seq)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE control_plane_outbox
         SET base_revision = ?, base_config_json = ?, last_error = NULL
         WHERE guild_id = ?",
    )
    .bind(revision)
    .bind(&config_json)
    .bind(&change.guild_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn rebase_outbox(
    pool: &SqlitePool,
    guild_id: &str,
    change_seq: i64,
    revision: i64,
    remote_config: &Value,
    merged_config: &Value,
) -> anyhow::Result<bool> {
    let remote = serde_json::to_string(remote_config)?;
    let merged = serde_json::to_string(merged_config)?;
    let result = sqlx::query(
        "UPDATE control_plane_outbox
         SET base_revision = ?, base_config_json = ?, config_json = ?, last_error = NULL
         WHERE guild_id = ? AND change_seq = ?",
    )
    .bind(revision)
    .bind(remote)
    .bind(merged)
    .bind(guild_id)
    .bind(change_seq)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Rebase only the baseline when a local slash-command write raced a remote
/// sync. This preserves the newer outbox configuration while updating its CAS
/// revision.
pub async fn rebase_outbox_baseline(
    pool: &SqlitePool,
    guild_id: &str,
    revision: i64,
    remote_config: &Value,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE control_plane_outbox SET base_revision = ?, base_config_json = ?, last_error = NULL
         WHERE guild_id = ?",
    )
    .bind(revision)
    .bind(serde_json::to_string(remote_config)?)
    .bind(guild_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_guild_error(
    pool: &SqlitePool,
    guild_id: &str,
    message: &str,
) -> anyhow::Result<()> {
    let message = message.chars().take(300).collect::<String>();
    sqlx::query(
        "INSERT INTO control_plane_state (guild_id, last_config_json, last_error)
         VALUES (?, ?, ?)
         ON CONFLICT(guild_id) DO UPDATE SET last_error = excluded.last_error",
    )
    .bind(guild_id)
    .bind(DEFAULT_CONFIG)
    .bind(&message)
    .execute(pool)
    .await
    .context("Failed to record website sync error")?;
    sqlx::query("UPDATE control_plane_outbox SET last_error = ? WHERE guild_id = ?")
        .bind(message)
        .bind(guild_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn mark_global_error(pool: &SqlitePool, message: &str) -> anyhow::Result<()> {
    let message = message.chars().take(300).collect::<String>();
    sqlx::query(
        "INSERT INTO control_plane_state (guild_id, last_config_json, last_error)
         VALUES ('__service__', ?, ?)
         ON CONFLICT(guild_id) DO UPDATE SET last_error = excluded.last_error",
    )
    .bind(DEFAULT_CONFIG)
    .bind(message)
    .execute(pool)
    .await
    .context("Failed to record website service error")?;
    Ok(())
}

pub async fn clear_global_error(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM control_plane_state WHERE guild_id = '__service__'")
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn mark_guild_synced(
    pool: &SqlitePool,
    guild_id: &str,
    revision: i64,
    config: &Value,
) -> anyhow::Result<()> {
    let json = serde_json::to_string(config)?;
    sqlx::query(
        "INSERT INTO control_plane_state
            (guild_id, applied_revision, last_config_json, last_sync_at, last_error, applying_remote)
         VALUES (?, ?, ?, ?, NULL, 0)
         ON CONFLICT(guild_id) DO UPDATE SET
            applied_revision = excluded.applied_revision,
            last_config_json = excluded.last_config_json,
            last_sync_at = excluded.last_sync_at,
            last_error = NULL,
            applying_remote = 0",
    )
    .bind(guild_id)
    .bind(revision)
    .bind(json)
    .bind(now_string())
    .execute(pool)
    .await
    .context("Failed to record applied website configuration revision")?;
    Ok(())
}

pub async fn last_applied_config(
    pool: &SqlitePool,
    guild_id: &str,
) -> anyhow::Result<(i64, Value)> {
    let row = sqlx::query_as::<_, (i64, String)>(
        "SELECT applied_revision, last_config_json FROM control_plane_state WHERE guild_id = ?",
    )
    .bind(guild_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some((revision, json)) => {
            Ok((revision, serde_json::from_str(&json).unwrap_or(Value::Null)))
        }
        None => Ok((0, serde_json::from_str(DEFAULT_CONFIG)?)),
    }
}

pub async fn last_sequence(pool: &SqlitePool) -> anyhow::Result<i64> {
    sqlx::query_scalar("SELECT sequence FROM control_plane_cursor WHERE id = 1")
        .fetch_one(pool)
        .await
        .context("Failed to read website configuration cursor")
}

pub async fn advance_sequence(pool: &SqlitePool, sequence: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE control_plane_cursor SET sequence = MAX(sequence, ?) WHERE id = 1")
        .bind(sequence)
        .execute(pool)
        .await
        .context("Failed to advance website configuration cursor")?;
    Ok(())
}

pub async fn list_website_guilds(pool: &SqlitePool) -> anyhow::Result<Vec<WebsiteGuild>> {
    sqlx::query_as::<_, WebsiteGuild>("SELECT guild_id FROM website_sync_guilds ORDER BY guild_id")
        .fetch_all(pool)
        .await
        .context("Failed to read installed server inventory")
}

pub async fn remove_website_guild(pool: &SqlitePool, guild_id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM website_sync_guilds WHERE guild_id = ?")
        .bind(guild_id)
        .execute(pool)
        .await
        .context("Failed to remove server from installed inventory")?;
    sqlx::query("UPDATE control_plane_outbox SET last_error = NULL WHERE guild_id = ?")
        .bind(guild_id)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE control_plane_state SET last_error = NULL WHERE guild_id = ?")
        .bind(guild_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Rebuilds the installed-guild list from the gateway Ready payload. The
/// names are refreshed from Discord before inventory is published.
pub async fn replace_website_guild_ids(
    pool: &SqlitePool,
    guild_ids: &[String],
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    if guild_ids.is_empty() {
        sqlx::query("DELETE FROM website_sync_guilds")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE control_plane_outbox SET last_error = NULL")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE control_plane_state SET last_error = NULL WHERE guild_id <> '__service__'",
        )
        .execute(&mut *tx)
        .await?;
    } else {
        let placeholders = std::iter::repeat_n("?", guild_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let query =
            format!("DELETE FROM website_sync_guilds WHERE guild_id NOT IN ({placeholders})");
        let mut statement = sqlx::query(&query);
        for guild_id in guild_ids {
            statement = statement.bind(guild_id);
        }
        statement.execute(&mut *tx).await?;

        let outbox_query = format!(
            "UPDATE control_plane_outbox SET last_error = NULL WHERE guild_id NOT IN ({placeholders})"
        );
        let mut outbox_statement = sqlx::query(&outbox_query);
        for guild_id in guild_ids {
            outbox_statement = outbox_statement.bind(guild_id);
        }
        outbox_statement.execute(&mut *tx).await?;

        let state_query = format!(
            "UPDATE control_plane_state SET last_error = NULL WHERE guild_id <> '__service__' AND guild_id NOT IN ({placeholders})"
        );
        let mut state_statement = sqlx::query(&state_query);
        for guild_id in guild_ids {
            state_statement = state_statement.bind(guild_id);
        }
        state_statement.execute(&mut *tx).await?;

        for guild_id in guild_ids {
            sqlx::query("INSERT OR IGNORE INTO website_sync_guilds (guild_id) VALUES (?)")
                .bind(guild_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn ensure_website_guild(pool: &SqlitePool, guild_id: &str) -> anyhow::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO website_sync_guilds (guild_id) VALUES (?)")
        .bind(guild_id)
        .execute(pool)
        .await
        .context("Failed to add server to installed inventory")?;
    Ok(())
}

pub async fn has_website_guild(pool: &SqlitePool, guild_id: &str) -> anyhow::Result<bool> {
    let exists =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM website_sync_guilds WHERE guild_id = ?")
            .bind(guild_id)
            .fetch_one(pool)
            .await?;
    Ok(exists != 0)
}

pub async fn has_sync_errors(pool: &SqlitePool) -> anyhow::Result<bool> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM control_plane_state WHERE last_error IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    Ok(count > 0)
}

pub async fn apply_remote_config(
    pool: &SqlitePool,
    guild_id: &str,
    expected_change_seq: Option<i64>,
    config: &Value,
) -> anyhow::Result<bool> {
    let prisoner_role = optional_id(config, "prisonerRoleId")?;
    let moderator_role = optional_id(config, "moderatorRoleId")?;
    let jail_channel = optional_id(config, "jailChannelId")?;
    let logs_channel = optional_id(config, "logsChannelId")?;
    let auto_release = required_bool(config, "autoReleaseEnabled")?;
    let quarantine = required_bool(config, "quarantineEnabled")?;
    let modules = config
        .get("quarantineModules")
        .context("Missing quarantine module map")?;
    let module_keys = [
        "dangerous_role_add",
        "dangerous_role_remove",
        "role_permission_escalation",
        "channel_permission_escalation",
        "jailed_role_changes",
        "channel_deletion",
        "webhook_raid",
    ];
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO control_plane_state (guild_id, last_config_json, applying_remote)
         VALUES (?, ?, 1)
         ON CONFLICT(guild_id) DO UPDATE SET applying_remote = 1",
    )
    .bind(guild_id)
    .bind(DEFAULT_CONFIG)
    .execute(&mut *tx)
    .await?;

    let current_change_seq = sqlx::query_scalar::<_, i64>(
        "SELECT change_seq FROM control_plane_outbox WHERE guild_id = ?",
    )
    .bind(guild_id)
    .fetch_optional(&mut *tx)
    .await?;
    if current_change_seq != expected_change_seq {
        sqlx::query("UPDATE control_plane_state SET applying_remote = 0 WHERE guild_id = ?")
            .bind(guild_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(false);
    }

    sqlx::query("INSERT OR IGNORE INTO guild_configs (guild_id) VALUES (?)")
        .bind(guild_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE guild_configs SET prisoner_role_id = ?, moderator_role_id = ?, jail_channel_id = ?,
            logs_channel_id = ?, auto_release_enabled = ?, quarantine_enabled = ?,
            setup_complete = CASE WHEN ? IS NOT NULL AND ? IS NOT NULL THEN 1 ELSE 0 END,
            updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE guild_id = ?",
    )
    .bind(prisoner_role.as_deref())
    .bind(moderator_role.as_deref())
    .bind(jail_channel.as_deref())
    .bind(logs_channel.as_deref())
    .bind(auto_release)
    .bind(quarantine)
    .bind(prisoner_role.as_deref())
    .bind(jail_channel.as_deref())
    .bind(guild_id)
    .execute(&mut *tx)
    .await?;

    for key in module_keys {
        let enabled = required_bool(modules, key)?;
        sqlx::query(
            "INSERT INTO quarantine_modules (guild_id, module_key, enabled, updated_at)
             VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(guild_id, module_key) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
        )
        .bind(guild_id)
        .bind(key)
        .bind(enabled)
        .execute(&mut *tx)
        .await?;
    }

    // The database write itself is guarded. The guard is cleared before the
    // network side effects so concurrent slash-command edits still enter the
    // durable outbox while this revision is being applied.
    sqlx::query("UPDATE control_plane_state SET applying_remote = 0 WHERE guild_id = ?")
        .bind(guild_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn current_config_json(pool: &SqlitePool, guild_id: &str) -> anyhow::Result<String> {
    let config = sqlx::query_scalar::<_, String>(
        "SELECT json_object(
            'prisonerRoleId', prisoner_role_id,
            'moderatorRoleId', moderator_role_id,
            'jailChannelId', jail_channel_id,
            'logsChannelId', logs_channel_id,
            'autoReleaseEnabled', json(CASE WHEN auto_release_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineEnabled', json(CASE WHEN quarantine_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineModules', json_object(
                'dangerous_role_add', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'dangerous_role_add'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'dangerous_role_remove', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'dangerous_role_remove'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'role_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'role_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'channel_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'jailed_role_changes', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'jailed_role_changes'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_deletion', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'channel_deletion'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'webhook_raid', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = guild_configs.guild_id AND module_key = 'webhook_raid'), 1) <> 0 THEN 'true' ELSE 'false' END)
            )
         ) FROM guild_configs WHERE guild_id = ?",
    )
    .bind(guild_id)
    .fetch_optional(pool)
    .await?
    .unwrap_or_else(|| DEFAULT_CONFIG.to_owned());
    Ok(config)
}

pub async fn record_sync_conflict(
    pool: &SqlitePool,
    guild_id: &str,
    revision: i64,
    fields: &[String],
) -> anyhow::Result<()> {
    let details = serde_json::json!({ "controlPlaneRevision": revision, "fields": fields, "resolution": "control_plane_wins_for_conflicting_fields" }).to_string();
    sqlx::query(
        "INSERT INTO audit_logs (guild_id, event_type, reason, details_json)
         VALUES (?, 'website_config_conflict', 'Concurrent website and bot configuration changes were merged', ?)",
    )
    .bind(guild_id)
    .bind(details)
    .execute(pool)
    .await
    .context("Failed to record website configuration conflict")?;
    Ok(())
}

fn optional_id(value: &Value, key: &str) -> anyhow::Result<Option<String>> {
    match value.get(key).context("Missing configuration field")? {
        Value::Null => Ok(None),
        Value::String(id)
            if id.len() >= 17 && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Ok(Some(id.clone()))
        }
        _ => anyhow::bail!("Invalid Discord ID in remote configuration field {key}"),
    }
}

fn required_bool(value: &Value, key: &str) -> anyhow::Result<bool> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .with_context(|| format!("Invalid or missing boolean field {key}"))
}

fn now_string() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_owned())
}
