use anyhow::{Context, bail};
use sqlx::SqlitePool;
use twilight_http::Client as HttpClient;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::{
    guild::Permissions,
    id::{
        Id,
        marker::{GuildMarker, RoleMarker, UserMarker},
    },
    util::Timestamp,
};

use crate::services::ratelimit::{self, Lane};

#[derive(CommandModel, CreateCommand)]
#[command(name = "warn", desc = "Record a warning for a member")]
pub struct WarnCommand {
    /// The member to warn.
    pub member: Id<UserMarker>,

    /// Why the warning is being recorded.
    pub reason: String,
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "timeout",
    desc = "Temporarily prevent a member from communicating"
)]
pub struct TimeoutCommand {
    /// The member to time out.
    pub member: Id<UserMarker>,

    /// Duration up to 28 days, such as 30m, 2h, or 1d.
    pub duration: String,

    /// Why the timeout is being applied.
    pub reason: String,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "case", desc = "View a moderation case and its timeline")]
pub struct CaseCommand {
    /// The case number.
    pub id: i64,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "casenote", desc = "Add an internal note to a moderation case")]
pub struct CaseNoteCommand {
    /// The case number.
    pub id: i64,

    /// Internal note visible only through moderator case commands.
    pub note: String,
}

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "memberhistory",
    desc = "View a member's moderation case history"
)]
pub struct MemberHistoryCommand {
    /// The member whose case history you want to view.
    pub member: Id<UserMarker>,
}

pub async fn record_warning(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
    target_id: Id<UserMarker>,
    reason: &str,
) -> anyhow::Result<i64> {
    crate::discord::ensure_moderator(http, pool, guild_id, actor_id, target_id).await?;
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 2_000 {
        bail!("A warning reason must contain 1 to 2000 characters");
    }

    crate::database::moderation_case_repository::create(
        pool,
        crate::database::moderation_case_repository::NewCase {
            guild_id: &guild_id.to_string(),
            target_user_id: &target_id.to_string(),
            moderator_id: &actor_id.to_string(),
            action_type: "warning",
            reason: Some(reason),
            status: "completed",
            expires_at: None,
            jail_record_id: None,
            related_case_id: None,
        },
    )
    .await
}

pub async fn apply_timeout(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
    target_id: Id<UserMarker>,
    duration: &str,
    reason: &str,
) -> anyhow::Result<i64> {
    let seconds = crate::services::duration::parse_duration_seconds(duration)?;
    if seconds > 2_419_200 {
        bail!("Timeouts cannot exceed 28 days");
    }
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 2_000 {
        bail!("A timeout reason must contain 1 to 2000 characters");
    }

    crate::discord::ensure_moderator(http, pool, guild_id, actor_id, target_id).await?;
    ensure_bot_can_timeout(http, guild_id, target_id).await?;

    let until = time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds);
    let until_discord =
        Timestamp::from_secs(until.unix_timestamp()).context("Invalid timeout expiry")?;
    let until_text = until
        .format(&time::format_description::well_known::Rfc3339)
        .context("Could not format timeout expiry")?;
    let actor_id_string = actor_id.to_string();
    let guild_id_string = guild_id.to_string();
    let target_id_string = target_id.to_string();
    let case_id = crate::database::moderation_case_repository::create(
        pool,
        crate::database::moderation_case_repository::NewCase {
            guild_id: &guild_id_string,
            target_user_id: &target_id_string,
            moderator_id: &actor_id_string,
            action_type: "timeout",
            reason: Some(reason),
            status: "active",
            expires_at: Some(&until_text),
            jail_record_id: None,
            related_case_id: None,
        },
    )
    .await?;

    if let Err(error) = ratelimit::guard(
        Lane::Member,
        http.update_guild_member(guild_id, target_id)
            .communication_disabled_until(Some(until_discord)),
    )
    .await
    {
        crate::database::moderation_case_repository::set_status(
            pool,
            case_id,
            "failed",
            &actor_id_string,
            &format!("Discord rejected timeout: {error}"),
        )
        .await
        .context("Discord rejected timeout and the case could not be marked failed")?;
        return Err(error.into());
    }

    crate::database::moderation_case_repository::add_event(
        pool,
        &guild_id_string,
        case_id,
        &actor_id_string,
        "applied",
        &format!("Timeout applied until {until_text}"),
    )
    .await
    .context("Timeout was applied but its case timeline could not be updated")?;
    Ok(case_id)
}

pub async fn case_details(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
    case_id: i64,
) -> anyhow::Result<String> {
    ensure_moderation_staff(http, pool, guild_id, actor_id).await?;
    let case =
        crate::database::moderation_case_repository::get(pool, &guild_id.to_string(), case_id)
            .await?
            .context("No case with that ID exists in this server")?;
    let events = crate::database::moderation_case_repository::events(pool, case_id).await?;
    let notes = crate::database::moderation_case_repository::notes(pool, case_id).await?;
    let mut message = format!(
        "**Case #{}**\nAction: {}\nMember: <@{}>\nModerator: <@{}>\nStatus: {}\nCreated: {}",
        case.id,
        case.action_type,
        case.target_user_id,
        case.moderator_id,
        case.status,
        case.created_at,
    );
    if let Some(reason) = case.reason.as_deref() {
        message.push_str(&format!("\nReason: {}", truncate_case_text(reason, 350)));
    }
    if let Some(expires_at) = case.expires_at.as_deref() {
        message.push_str(&format!("\nExpires: {expires_at}"));
    }
    if let Some(related_case_id) = case.related_case_id {
        message.push_str(&format!("\nRelated case: `#{related_case_id}`"));
    }
    message.push_str("\n\n**Timeline**");
    for event in events.iter().rev() {
        let actor = event
            .actor_id
            .as_deref()
            .map(|actor_id| format!(" by <@{actor_id}>"))
            .unwrap_or_default();
        let details = if event.details.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_case_text(&event.details, 120))
        };
        message.push_str(&format!(
            "\n{} — {}{}{}",
            event.created_at, event.event_type, actor, details
        ));
    }
    if !notes.is_empty() {
        message.push_str("\n\n**Internal notes**");
        for note in notes.iter().rev() {
            message.push_str(&format!(
                "\n{} (<@{}>): {}",
                note.created_at,
                note.actor_id,
                truncate_case_text(&note.note, 120)
            ));
        }
    }
    Ok(truncate_case_text(&message, 1_900))
}

pub async fn add_case_note(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
    case_id: i64,
    note: &str,
) -> anyhow::Result<()> {
    ensure_moderation_staff(http, pool, guild_id, actor_id).await?;
    crate::database::moderation_case_repository::add_note(
        pool,
        &guild_id.to_string(),
        case_id,
        &actor_id.to_string(),
        note,
    )
    .await
}

pub async fn member_history(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
    target_id: Id<UserMarker>,
) -> anyhow::Result<String> {
    ensure_moderation_staff(http, pool, guild_id, actor_id).await?;
    let cases = crate::database::moderation_case_repository::member_history(
        pool,
        &guild_id.to_string(),
        &target_id.to_string(),
        10,
    )
    .await?;
    if cases.is_empty() {
        return Ok(format!("No moderation cases found for <@{target_id}>."));
    }
    let mut message = format!("**Recent moderation cases for <@{target_id}>**");
    for case in cases.iter().rev() {
        message.push_str(&format!(
            "\n`#{}` {} — {} — {} — {}",
            case.id,
            case.created_at,
            case.action_type,
            case.status,
            case.reason
                .as_deref()
                .map(|reason| truncate_case_text(reason, 100))
                .unwrap_or_else(|| "No reason recorded".to_owned())
        ));
    }
    Ok(truncate_case_text(&message, 1_900))
}

async fn ensure_moderation_staff(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    actor_id: Id<UserMarker>,
) -> anyhow::Result<()> {
    let guild = ratelimit::guard(Lane::Read, http.guild(guild_id))
        .await?
        .model()
        .await?;
    if actor_id == guild.owner_id {
        return Ok(());
    }

    let config =
        crate::database::config_repository::get_guild_config(pool, &guild_id.to_string()).await?;
    if let Some(role_id) = config
        .and_then(|config| config.moderator_role_id)
        .and_then(|role_id| role_id.parse::<u64>().ok())
        .map(Id::<RoleMarker>::new)
    {
        let member = ratelimit::guard(Lane::Read, http.guild_member(guild_id, actor_id))
            .await?
            .model()
            .await?;
        if member.roles.contains(&role_id) {
            return Ok(());
        }
    }

    crate::discord::ensure_permission(
        http,
        guild_id,
        actor_id,
        Permissions::MANAGE_ROLES,
        "You need the configured Moderator role or Manage Roles permission to view moderation cases.",
    )
    .await
}

async fn ensure_bot_can_timeout(
    http: &HttpClient,
    guild_id: Id<GuildMarker>,
    target_id: Id<UserMarker>,
) -> anyhow::Result<()> {
    let bot_user = ratelimit::guard(Lane::Read, http.current_user())
        .await?
        .model()
        .await?;
    let bot_member = ratelimit::guard(Lane::Read, http.guild_member(guild_id, bot_user.id))
        .await?
        .model()
        .await
        .context("Could not retrieve the bot's server membership")?;
    let target = ratelimit::guard(Lane::Read, http.guild_member(guild_id, target_id))
        .await?
        .model()
        .await
        .context("Could not retrieve the target member")?;
    let roles = ratelimit::guard(Lane::Read, http.roles(guild_id))
        .await?
        .models()
        .await?;
    let everyone_id: Id<RoleMarker> = guild_id.cast();
    let everyone = roles
        .iter()
        .find(|role| role.id == everyone_id)
        .context("Could not find the @everyone role")?;

    let mut bot_permissions = everyone.permissions;
    let mut bot_highest_position = 0_i64;
    for role_id in &bot_member.roles {
        if let Some(role) = roles.iter().find(|role| role.id == *role_id) {
            bot_permissions |= role.permissions;
            bot_highest_position = bot_highest_position.max(role.position);
        }
    }
    if !bot_permissions.contains(Permissions::ADMINISTRATOR)
        && !bot_permissions.contains(Permissions::MODERATE_MEMBERS)
    {
        bail!("The bot needs Moderate Members permission to apply a timeout.");
    }

    let mut target_permissions = everyone.permissions;
    let mut target_highest_position = 0_i64;
    for role_id in &target.roles {
        if let Some(role) = roles.iter().find(|role| role.id == *role_id) {
            target_permissions |= role.permissions;
            target_highest_position = target_highest_position.max(role.position);
        }
    }
    if target_permissions.contains(Permissions::ADMINISTRATOR) {
        bail!("Members with Administrator permission cannot be timed out.");
    }
    if bot_highest_position <= target_highest_position {
        bail!("The bot's highest role must be above the member's highest role to apply a timeout.");
    }
    Ok(())
}

fn truncate_case_text(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }

    let mut truncated: String = value.chars().take(max_chars.saturating_sub(3)).collect();
    truncated.push_str("...");
    truncated
}
