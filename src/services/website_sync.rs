use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, StatusCode, body::Bytes};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::sync::Notify;
use twilight_http::Client as DiscordHttp;
use twilight_model::{
    guild::Permissions,
    id::{Id, marker::GuildMarker},
};
use url::{Host, Url};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    database::control_plane_repository as repository,
    services::ratelimit::{self, Lane},
};

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;
type HmacSha256 = Hmac<Sha256>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const INVENTORY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(5);
const OUTBOX_INTERVAL: Duration = Duration::from_secs(5);
const RETRY_ATTEMPTS: usize = 6;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct SyncHandle {
    inventory_changed: Arc<Notify>,
}

impl SyncHandle {
    pub fn refresh_inventory(&self) {
        self.inventory_changed.notify_one();
    }
}

#[derive(Clone)]
struct ControlPlane {
    client: HttpClient,
    base_url: String,
    key_id: String,
    secret: Arc<Zeroizing<Vec<u8>>>,
}

struct ApiResponse {
    status: StatusCode,
    body: Bytes,
    retry_after: Option<Duration>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoteConfig {
    prisoner_role_id: Option<String>,
    moderator_role_id: Option<String>,
    jail_channel_id: Option<String>,
    logs_channel_id: Option<String>,
    auto_release_enabled: bool,
    quarantine_enabled: bool,
    quarantine_modules: QuarantineModules,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct QuarantineModules {
    dangerous_role_add: bool,
    dangerous_role_remove: bool,
    role_permission_escalation: bool,
    channel_permission_escalation: bool,
    jailed_role_changes: bool,
    channel_deletion: bool,
    webhook_raid: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InventoryBody {
    schema_version: u8,
    event_id: String,
    bot_version: String,
    full_snapshot: bool,
    removed_guild_ids: Vec<String>,
    guilds: Vec<InventoryGuild>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InventoryGuild {
    id: String,
    name: String,
    icon: Option<String>,
    roles: Vec<InventoryRole>,
    channels: Vec<InventoryChannel>,
    setup_complete: bool,
    config_revision: i64,
    config: RemoteConfig,
}

#[derive(Serialize)]
struct InventoryRole {
    id: String,
    name: String,
    position: i32,
    managed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InventoryChannel {
    id: String,
    name: String,
    #[serde(rename = "type")]
    channel_type: u8,
    parent_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatBody {
    event_id: String,
    version: &'static str,
    status: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboxBody {
    schema_version: u8,
    expected_revision: i64,
    config: RemoteConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigEventPage {
    events: Vec<ConfigEvent>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigEvent {
    sequence: i64,
    guild_id: String,
    schema_version: u8,
    revision: i64,
    config: Value,
}

#[derive(Deserialize)]
struct ConflictBody {
    revision: i64,
    config: Value,
}

/// Starts the optional website adapter. Missing or malformed optional settings
/// are logged and leave the bot running with its existing local behavior.
pub fn spawn(pool: SqlitePool, discord_token: String) -> Option<SyncHandle> {
    let base_url = match std::env::var("CONTROL_PLANE_URL") {
        Ok(value) if !value.trim().is_empty() => value.trim().trim_end_matches('/').to_owned(),
        _ => return None,
    };
    let key_id = match std::env::var("CONTROL_PLANE_KEY_ID") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => {
            tracing::warn!(
                "Website synchronization is disabled because CONTROL_PLANE_KEY_ID is missing"
            );
            return None;
        }
    };
    let secret = match std::env::var("CONTROL_PLANE_SECRET")
        .ok()
        .and_then(|value| STANDARD.decode(value.trim()).ok())
        .map(Zeroizing::new)
    {
        Some(secret) if secret.len() >= 32 => secret,
        _ => {
            tracing::warn!(
                "Website synchronization is disabled because CONTROL_PLANE_SECRET is missing or invalid"
            );
            return None;
        }
    };
    if !valid_base_url(&base_url) {
        tracing::warn!(
            "Website synchronization is disabled because CONTROL_PLANE_URL must be an HTTPS origin (HTTP is allowed only for localhost)"
        );
        return None;
    }

    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new()).build(connector);
    let control_plane = ControlPlane {
        client,
        base_url,
        key_id,
        secret: Arc::new(secret),
    };
    let inventory_changed = Arc::new(Notify::new());
    let handle = SyncHandle {
        inventory_changed: inventory_changed.clone(),
    };
    tokio::spawn(run_worker(
        pool,
        DiscordHttp::new(discord_token),
        control_plane,
        inventory_changed,
    ));
    tracing::info!("Website control-plane synchronization is enabled");
    Some(handle)
}

fn valid_base_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }

    match (url.scheme(), url.host()) {
        ("https", Some(_)) => true,
        ("http", Some(Host::Domain(host))) => host.eq_ignore_ascii_case("localhost"),
        ("http", Some(Host::Ipv4(address))) => address.is_loopback(),
        ("http", Some(Host::Ipv6(address))) => address.is_loopback(),
        _ => false,
    }
}

async fn run_worker(
    pool: SqlitePool,
    discord: DiscordHttp,
    control_plane: ControlPlane,
    inventory_changed: Arc<Notify>,
) {
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    let mut inventory = tokio::time::interval_at(
        tokio::time::Instant::now() + INVENTORY_INTERVAL,
        INVENTORY_INTERVAL,
    );
    let mut config_poll = tokio::time::interval_at(
        tokio::time::Instant::now() + CONFIG_POLL_INTERVAL,
        CONFIG_POLL_INTERVAL,
    );
    let mut outbox = tokio::time::interval_at(
        tokio::time::Instant::now() + OUTBOX_INTERVAL,
        OUTBOX_INTERVAL,
    );

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if let Err(error) = send_heartbeat(&pool, &control_plane).await {
                    tracing::warn!(?error, "Website heartbeat synchronization failed");
                }
            }
            _ = inventory.tick() => {
                if let Err(error) = publish_inventory(&pool, &discord, &control_plane).await {
                    record_global_error(&pool, &error).await;
                    tracing::warn!(?error, "Website inventory synchronization failed");
                }
            }
            _ = config_poll.tick() => {
                if let Err(error) = poll_remote_configs(&pool, &discord, &control_plane).await {
                    tracing::warn!(?error, "Website configuration poll failed");
                }
            }
            _ = outbox.tick() => {
                flush_local_outbox(&pool, &discord, &control_plane).await;
            }
            _ = inventory_changed.notified() => {
                // Coalesce role/channel/guild gateway bursts into one snapshot.
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Err(error) = publish_inventory(&pool, &discord, &control_plane).await {
                    record_global_error(&pool, &error).await;
                    tracing::warn!(?error, "Website inventory refresh failed");
                }
            }
        }
    }
}

async fn send_heartbeat(pool: &SqlitePool, api: &ControlPlane) -> anyhow::Result<()> {
    let status = if repository::has_sync_errors(pool).await? {
        "degraded"
    } else {
        "online"
    };
    let payload = HeartbeatBody {
        event_id: Uuid::new_v4().to_string(),
        version: env!("CARGO_PKG_VERSION"),
        status,
    };
    let response = api.post("/api/internal/bot/heartbeat", &payload).await?;
    expect_success(response, "heartbeat").await?;
    Ok(())
}

async fn publish_inventory(
    pool: &SqlitePool,
    discord: &DiscordHttp,
    api: &ControlPlane,
) -> anyhow::Result<()> {
    let installed = repository::list_website_guilds(pool).await?;
    let mut guilds = Vec::with_capacity(installed.len());
    for installed_guild in installed {
        let raw_id = installed_guild
            .guild_id
            .parse::<u64>()
            .context("Installed server inventory contains an invalid Discord ID")?;
        let guild_id = Id::<GuildMarker>::new(raw_id);
        let guild = ratelimit::guard(Lane::Read, discord.guild(guild_id))
            .await
            .with_context(|| {
                format!(
                    "Could not read installed server {}",
                    installed_guild.guild_id
                )
            })?
            .model()
            .await
            .context("Could not parse installed server information from Discord")?;
        let roles = ratelimit::guard(Lane::Read, discord.roles(guild_id))
            .await?
            .models()
            .await
            .context("Could not read installed server roles from Discord")?;
        let channels = ratelimit::guard(Lane::Read, discord.guild_channels(guild_id))
            .await?
            .models()
            .await
            .context("Could not read installed server channels from Discord")?;
        let (config_revision, _) =
            repository::last_applied_config(pool, &installed_guild.guild_id).await?;
        let config: RemoteConfig = serde_json::from_str(
            &repository::current_config_json(pool, &installed_guild.guild_id).await?,
        )
        .context("The bot's SQLite configuration does not match schema version 1")?;
        let setup_complete =
            crate::database::config_repository::get_guild_config(pool, &installed_guild.guild_id)
                .await?
                .is_some_and(|config| config.setup_complete);

        guilds.push(InventoryGuild {
            id: guild_id.to_string(),
            name: guild.name,
            icon: guild.icon.map(|icon| icon.to_string()),
            roles: roles
                .into_iter()
                .map(|role| InventoryRole {
                    id: role.id.to_string(),
                    name: role.name,
                    position: role.position.clamp(0, i32::MAX as i64) as i32,
                    managed: role.managed,
                })
                .collect(),
            channels: channels
                .into_iter()
                .map(|channel| InventoryChannel {
                    id: channel.id.to_string(),
                    name: channel.name.unwrap_or_else(|| "hidden-channel".to_owned()),
                    channel_type: u8::from(channel.kind),
                    parent_id: channel.parent_id.map(|parent| parent.to_string()),
                })
                .collect(),
            setup_complete,
            config_revision,
            config,
        });
    }
    let payload = InventoryBody {
        schema_version: 1,
        event_id: Uuid::new_v4().to_string(),
        bot_version: env!("CARGO_PKG_VERSION").to_owned(),
        full_snapshot: true,
        removed_guild_ids: Vec::new(),
        guilds,
    };
    let response = api.post("/api/internal/bot/inventory", &payload).await?;
    expect_success(response, "inventory").await?;
    repository::clear_global_error(pool).await?;
    tracing::info!(
        guild_count = payload.guilds.len(),
        "Published installed server inventory"
    );
    Ok(())
}

async fn poll_remote_configs(
    pool: &SqlitePool,
    discord: &DiscordHttp,
    api: &ControlPlane,
) -> anyhow::Result<()> {
    let cursor = repository::last_sequence(pool).await?;
    let path = format!("/api/internal/bot/configs?after={cursor}&limit=100");
    let response = api.get(&path).await?;
    let response = expect_success(response, "configuration poll").await?;
    let page: ConfigEventPage = serde_json::from_slice(&response.body)
        .context("Website returned an invalid configuration event batch")?;

    for event in page.events {
        if event.sequence <= repository::last_sequence(pool).await? {
            continue;
        }
        if let Err(error) = apply_config_event(pool, discord, &event).await {
            record_guild_error(pool, &event.guild_id, &error).await;
            tracing::warn!(?error, guild_id = %event.guild_id, revision = event.revision, "Could not apply website configuration revision; it will be retried");
            break;
        }
        repository::advance_sequence(pool, event.sequence).await?;
    }
    Ok(())
}

async fn apply_config_event(
    pool: &SqlitePool,
    discord: &DiscordHttp,
    event: &ConfigEvent,
) -> anyhow::Result<()> {
    if event.schema_version != 1 || event.revision < 0 {
        bail!("Website sent an unsupported configuration schema or revision");
    }
    let guild_id = event
        .guild_id
        .parse::<u64>()
        .context("Website event contains an invalid Discord server ID")?;
    let Some(guild_id) = Id::<GuildMarker>::new_checked(guild_id) else {
        bail!("Website event contains an invalid Discord server ID");
    };
    if !repository::has_website_guild(pool, &event.guild_id).await? {
        // Events for a guild removed while the bot was offline do not require
        // a local write. Advancing keeps the global cursor from getting stuck.
        return Ok(());
    }

    let remote_value = canonical_config(&event.config)?;
    let (_, baseline) = repository::last_applied_config(pool, &event.guild_id).await?;
    let pending_change = repository::get_outbox(pool, &event.guild_id).await?;
    let (target, conflicts) = match &pending_change {
        Some(change) => merge_configs(
            &serde_json::from_str::<Value>(&change.base_config_json)?,
            &serde_json::from_str::<Value>(&change.config_json)?,
            &remote_value,
        )?,
        None => (remote_value.clone(), Vec::new()),
    };
    let jail_settings_changed = jail_settings_differ(&baseline, &target);
    validate_live_config(pool, discord, guild_id, &target).await?;
    let applied = repository::apply_remote_config(
        pool,
        &event.guild_id,
        pending_change.as_ref().map(|change| change.change_seq),
        &target,
    )
    .await?;
    if !applied {
        bail!("Local bot settings changed during synchronization; retrying the merge");
    }
    if jail_settings_changed {
        let updated = crate::services::discord_moderation::apply_website_jail_configuration(
            discord, pool, guild_id,
        )
        .await?;
        let outcome =
            crate::services::discord_moderation::reconcile_guild(discord, pool, guild_id).await?;
        if outcome.truncated {
            bail!(
                "Jail reconciliation reached its per-pass limit after {updated} permission updates"
            );
        }
    }
    if !conflicts.is_empty() {
        repository::record_sync_conflict(pool, &event.guild_id, event.revision, &conflicts).await?;
    }
    repository::mark_guild_synced(pool, &event.guild_id, event.revision, &remote_value).await?;
    if let Some(change) = pending_change {
        let rebased = repository::rebase_outbox(
            pool,
            &event.guild_id,
            change.change_seq,
            event.revision,
            &remote_value,
            &target,
        )
        .await?;
        if !rebased {
            repository::rebase_outbox_baseline(
                pool,
                &event.guild_id,
                event.revision,
                &remote_value,
            )
            .await?;
        }
    }
    Ok(())
}

async fn flush_local_outbox(pool: &SqlitePool, discord: &DiscordHttp, api: &ControlPlane) {
    let changes = match repository::list_outbox(pool).await {
        Ok(changes) => changes,
        Err(error) => {
            tracing::warn!(?error, "Could not read local configuration outbox");
            return;
        }
    };
    for change in changes {
        match repository::has_website_guild(pool, &change.guild_id).await {
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(?error, guild_id = %change.guild_id, "Could not check whether a pending config belongs to an installed server");
                continue;
            }
            Ok(true) => {}
        }
        if let Err(error) = publish_local_change(pool, discord, api, &change).await {
            record_guild_error(pool, &change.guild_id, &error).await;
            tracing::warn!(?error, guild_id = %change.guild_id, "Local configuration is waiting to synchronize with the website");
        }
    }
}

async fn publish_local_change(
    pool: &SqlitePool,
    discord: &DiscordHttp,
    api: &ControlPlane,
    change: &crate::database::control_plane_repository::OutboxChange,
) -> anyhow::Result<()> {
    let config = canonical_config(&serde_json::from_str::<Value>(&change.config_json)?)?;
    let payload = OutboxBody {
        schema_version: 1,
        expected_revision: change.base_revision,
        config: serde_json::from_value(config.clone())?,
    };
    let path = format!("/api/internal/bot/guilds/{}/config", change.guild_id);
    let response = api.post(&path, &payload).await?;
    if response.status == StatusCode::CONFLICT {
        let conflict: ConflictBody = serde_json::from_slice(&response.body)
            .context("Website returned an invalid configuration conflict")?;
        let remote = canonical_config(&conflict.config)?;
        let latest = repository::get_outbox(pool, &change.guild_id)
            .await?
            .unwrap_or_else(|| change.clone());
        let latest_base: Value = serde_json::from_str(&latest.base_config_json)?;
        let latest_config = canonical_config(&serde_json::from_str::<Value>(&latest.config_json)?)?;
        let (merged, conflicts) = merge_configs(&latest_base, &latest_config, &remote)?;
        if !conflicts.is_empty() {
            repository::record_sync_conflict(pool, &change.guild_id, conflict.revision, &conflicts)
                .await?;
            if let Ok(guild_id) = change.guild_id.parse::<u64>() {
                let guild_id = Id::<GuildMarker>::new(guild_id);
                let message = format!(
                    "**Website and bot settings changed at the same time**\nConflicting settings were resolved to the newer website revision `{}`: `{}`",
                    conflict.revision,
                    conflicts.join("`, `"),
                );
                if let Err(error) = crate::services::discord_moderation::send_moderation_log(
                    discord, pool, guild_id, &message,
                )
                .await
                {
                    tracing::debug!(?error, guild_id = %change.guild_id, "Could not post configuration conflict log");
                }
            }
        }
        let guild_id = Id::<GuildMarker>::new(
            change
                .guild_id
                .parse::<u64>()
                .context("Invalid guild ID in outbox")?,
        );
        validate_live_config(pool, discord, guild_id, &merged).await?;
        let applied = repository::apply_remote_config(
            pool,
            &change.guild_id,
            Some(latest.change_seq),
            &merged,
        )
        .await?;
        if !applied {
            bail!("Local bot settings changed during conflict resolution; retrying the merge");
        }
        if jail_settings_differ(&latest_base, &merged) {
            crate::services::discord_moderation::apply_website_jail_configuration(
                discord, pool, guild_id,
            )
            .await?;
            let outcome =
                crate::services::discord_moderation::reconcile_guild(discord, pool, guild_id)
                    .await?;
            if outcome.truncated {
                bail!("Jail reconciliation did not finish after a configuration conflict");
            }
        }
        repository::mark_guild_synced(pool, &change.guild_id, conflict.revision, &remote).await?;
        let still_same = repository::rebase_outbox(
            pool,
            &change.guild_id,
            latest.change_seq,
            conflict.revision,
            &remote,
            &merged,
        )
        .await?;
        if !still_same {
            repository::rebase_outbox_baseline(pool, &change.guild_id, conflict.revision, &remote)
                .await?;
        }
        return Ok(());
    }
    let response = expect_success(response, "configuration publish").await?;
    #[derive(Deserialize)]
    struct PublishResult {
        revision: i64,
        config: Value,
    }
    let accepted: PublishResult = serde_json::from_slice(&response.body)
        .context("Website returned an invalid configuration acknowledgement")?;
    let central_config = canonical_config(&accepted.config)?;
    repository::complete_outbox(pool, change, accepted.revision, &central_config).await?;
    Ok(())
}

fn canonical_config(value: &Value) -> anyhow::Result<Value> {
    let config: RemoteConfig = serde_json::from_value(value.clone())
        .context("Configuration does not match schema version 1")?;
    for id in [
        config.prisoner_role_id.as_deref(),
        config.moderator_role_id.as_deref(),
        config.jail_channel_id.as_deref(),
        config.logs_channel_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !valid_snowflake(id) {
            bail!("Configuration contains an invalid Discord ID");
        }
    }
    Ok(serde_json::to_value(config)?)
}

fn valid_snowflake(value: &str) -> bool {
    (17..=20).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

async fn validate_live_config(
    pool: &SqlitePool,
    discord: &DiscordHttp,
    guild_id: Id<GuildMarker>,
    value: &Value,
) -> anyhow::Result<()> {
    let config: RemoteConfig = serde_json::from_value(value.clone())?;
    let guild_id_string = guild_id.to_string();
    if let Some(current) =
        crate::database::config_repository::get_guild_config(pool, &guild_id_string).await?
    {
        if current.setup_complete
            && (config.prisoner_role_id.is_none() || config.jail_channel_id.is_none())
        {
            bail!("A configured jail cannot be cleared through website synchronization");
        }
    }

    let roles = ratelimit::guard(Lane::Read, discord.roles(guild_id))
        .await?
        .models()
        .await?;
    let channels = ratelimit::guard(Lane::Read, discord.guild_channels(guild_id))
        .await?
        .models()
        .await?;
    if let Some(id) = config.prisoner_role_id {
        let role = roles
            .iter()
            .find(|role| role.id.to_string() == id)
            .context("Selected Prisoner role no longer exists in this server")?;
        if role.managed || role.permissions.contains(Permissions::ADMINISTRATOR) {
            bail!("The Prisoner role must be a regular role without Administrator permission");
        }
    }
    if let Some(id) = config.moderator_role_id {
        if !roles.iter().any(|role| role.id.to_string() == id) {
            bail!("Selected moderator role no longer exists in this server");
        }
    }
    for (label, channel_id) in [
        ("Jail channel", config.jail_channel_id),
        ("Log channel", config.logs_channel_id),
    ] {
        if let Some(channel_id) = channel_id {
            let channel = channels
                .iter()
                .find(|channel| channel.id.to_string() == channel_id)
                .with_context(|| format!("Selected {label} no longer exists in this server"))?;
            if u8::from(channel.kind) != 0 {
                bail!("{label} must be a standard text channel");
            }
        }
    }
    Ok(())
}

fn jail_settings_differ(before: &Value, after: &Value) -> bool {
    ["prisonerRoleId", "jailChannelId"]
        .iter()
        .any(|key| before.get(key) != after.get(key))
}

fn merge_configs(
    base: &Value,
    local: &Value,
    remote: &Value,
) -> anyhow::Result<(Value, Vec<String>)> {
    let mut merged = remote
        .as_object()
        .cloned()
        .context("Remote configuration must be an object")?;
    let base_obj = base
        .as_object()
        .context("Base configuration must be an object")?;
    let local_obj = local
        .as_object()
        .context("Local configuration must be an object")?;
    let remote_obj = remote
        .as_object()
        .context("Remote configuration must be an object")?;
    let mut collisions = Vec::new();

    for key in [
        "prisonerRoleId",
        "moderatorRoleId",
        "jailChannelId",
        "logsChannelId",
        "autoReleaseEnabled",
        "quarantineEnabled",
    ] {
        merge_field(
            key,
            base_obj,
            local_obj,
            remote_obj,
            &mut merged,
            &mut collisions,
        );
    }

    let base_modules = base_obj
        .get("quarantineModules")
        .and_then(Value::as_object)
        .context("Base configuration is missing quarantine modules")?;
    let local_modules = local_obj
        .get("quarantineModules")
        .and_then(Value::as_object)
        .context("Local configuration is missing quarantine modules")?;
    let remote_modules = remote_obj
        .get("quarantineModules")
        .and_then(Value::as_object)
        .context("Remote configuration is missing quarantine modules")?;
    let mut merged_modules = remote_modules.clone();
    for key in [
        "dangerous_role_add",
        "dangerous_role_remove",
        "role_permission_escalation",
        "channel_permission_escalation",
        "jailed_role_changes",
        "channel_deletion",
        "webhook_raid",
    ] {
        let name = format!("quarantineModules.{key}");
        let (value, collision) = merge_value(
            base_modules.get(key),
            local_modules.get(key),
            remote_modules.get(key),
        );
        if collision {
            collisions.push(name);
        }
        if let Some(value) = value {
            merged_modules.insert(key.to_owned(), value.clone());
        }
    }
    merged.insert(
        "quarantineModules".to_owned(),
        Value::Object(merged_modules),
    );
    let merged = canonical_config(&Value::Object(merged))?;
    Ok((merged, collisions))
}

fn merge_field(
    key: &str,
    base: &Map<String, Value>,
    local: &Map<String, Value>,
    remote: &Map<String, Value>,
    merged: &mut Map<String, Value>,
    collisions: &mut Vec<String>,
) {
    let (value, collision) = merge_value(base.get(key), local.get(key), remote.get(key));
    if collision {
        collisions.push(key.to_owned());
    }
    if let Some(value) = value {
        merged.insert(key.to_owned(), value.clone());
    }
}

fn merge_value<'a>(
    base: Option<&'a Value>,
    local: Option<&'a Value>,
    remote: Option<&'a Value>,
) -> (Option<&'a Value>, bool) {
    if local == base {
        (remote, false)
    } else if remote == base || local == remote {
        (local, false)
    } else {
        (remote, true)
    }
}

async fn expect_success(response: ApiResponse, operation: &str) -> anyhow::Result<ApiResponse> {
    if response.status.is_success() {
        return Ok(response);
    }
    bail!("Website {operation} returned HTTP {}", response.status);
}

async fn record_global_error(pool: &SqlitePool, error: &anyhow::Error) {
    if let Err(record_error) = repository::mark_global_error(pool, &error.to_string()).await {
        tracing::warn!(
            ?record_error,
            "Could not persist website synchronization error"
        );
    }
}

async fn record_guild_error(pool: &SqlitePool, guild_id: &str, error: &anyhow::Error) {
    if let Err(record_error) =
        repository::mark_guild_error(pool, guild_id, &error.to_string()).await
    {
        tracing::warn!(
            ?record_error,
            guild_id,
            "Could not persist guild synchronization error"
        );
    }
}

impl ControlPlane {
    async fn get(&self, path: &str) -> anyhow::Result<ApiResponse> {
        self.request(Method::GET, path, Bytes::new()).await
    }

    async fn post<T: Serialize>(&self, path: &str, value: &T) -> anyhow::Result<ApiResponse> {
        self.request(Method::POST, path, Bytes::from(serde_json::to_vec(value)?))
            .await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> anyhow::Result<ApiResponse> {
        for attempt in 0..RETRY_ATTEMPTS {
            let result = tokio::time::timeout(
                REQUEST_TIMEOUT,
                self.request_once(method.clone(), path, body.clone()),
            )
            .await;
            match result {
                Ok(Ok(response))
                    if response.status == StatusCode::TOO_MANY_REQUESTS
                        || response.status.is_server_error() =>
                {
                    if attempt + 1 == RETRY_ATTEMPTS {
                        return Ok(response);
                    }
                    let delay = response.retry_after.unwrap_or_else(|| retry_delay(attempt));
                    tokio::time::sleep(delay.min(Duration::from_secs(30))).await;
                }
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(error)) => {
                    if attempt + 1 == RETRY_ATTEMPTS {
                        return Err(error);
                    }
                    tracing::debug!(
                        attempt = attempt + 1,
                        ?error,
                        "Retrying website control-plane request"
                    );
                    tokio::time::sleep(retry_delay(attempt)).await;
                }
                Err(_) => {
                    if attempt + 1 == RETRY_ATTEMPTS {
                        bail!(
                            "Website control-plane request timed out after {RETRY_ATTEMPTS} attempts"
                        );
                    }
                    tokio::time::sleep(retry_delay(attempt)).await;
                }
            }
        }
        bail!("Website control-plane request failed after {RETRY_ATTEMPTS} attempts")
    }

    async fn request_once(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> anyhow::Result<ApiResponse> {
        if !path.starts_with('/') || path.contains('#') {
            bail!("Invalid control-plane request path");
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("System clock is before Unix epoch")?
            .as_secs()
            .to_string();
        let nonce = Uuid::new_v4().to_string();
        let body_hash = format!("{:x}", Sha256::digest(&body));
        let canonical = format!(
            "{}\n{}\n{}\n{}\n{}",
            method.as_str(),
            path,
            timestamp,
            nonce,
            body_hash
        );
        let mut signer =
            HmacSha256::new_from_slice(self.secret.as_slice()).context("Invalid HMAC secret")?;
        signer.update(canonical.as_bytes());
        let signature = signer
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{}", self.base_url, path))
            .header("Content-Type", "application/json")
            .header("X-Bot-Key-Id", &self.key_id)
            .header("X-Bot-Timestamp", timestamp)
            .header("X-Bot-Nonce", nonce)
            .header("X-Bot-Signature", signature)
            .body(Full::new(body))?;
        let response = self
            .client
            .request(request)
            .await
            .context("Could not reach website control plane")?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| Duration::from_secs_f64(seconds.min(30.0)));
        let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Could not read control-plane response within 8 MiB limit: {error}")
            })?
            .to_bytes();
        Ok(ApiResponse {
            status,
            body,
            retry_after,
        })
    }
}

fn retry_delay(attempt: usize) -> Duration {
    let base_millis = 500_u64
        .saturating_mul(2_u64.saturating_pow(attempt as u32))
        .min(10_000);
    let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) % 350;
    Duration::from_millis(base_millis + jitter)
}

#[cfg(test)]
mod tests {
    use super::{canonical_config, merge_configs, valid_base_url};
    use serde_json::json;

    fn config() -> serde_json::Value {
        json!({
            "prisonerRoleId": null,
            "moderatorRoleId": null,
            "jailChannelId": null,
            "logsChannelId": null,
            "autoReleaseEnabled": true,
            "quarantineEnabled": false,
            "quarantineModules": {
                "dangerous_role_add": true,
                "dangerous_role_remove": true,
                "role_permission_escalation": true,
                "channel_permission_escalation": true,
                "jailed_role_changes": true,
                "channel_deletion": true,
                "webhook_raid": true
            }
        })
    }

    #[test]
    fn merges_disjoint_changes_and_records_same_field_conflicts() {
        let base = config();
        let mut local = base.clone();
        local["prisonerRoleId"] = json!("123456789012345678");
        let mut remote = base.clone();
        remote["quarantineEnabled"] = json!(true);
        let (merged, conflicts) = merge_configs(&base, &local, &remote).unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(merged["prisonerRoleId"], "123456789012345678");
        assert_eq!(merged["quarantineEnabled"], true);

        remote["prisonerRoleId"] = json!("223456789012345678");
        let (merged, conflicts) = merge_configs(&base, &local, &remote).unwrap();
        assert_eq!(conflicts, vec!["prisonerRoleId"]);
        assert_eq!(merged["prisonerRoleId"], "223456789012345678");
    }

    #[test]
    fn rejects_unknown_schema_fields() {
        let mut value = config();
        value["administrator"] = json!(true);
        assert!(canonical_config(&value).is_err());
    }

    #[test]
    fn accepts_https_origins_and_only_exact_local_http_hosts() {
        assert!(valid_base_url("https://control.example.com"));
        assert!(valid_base_url("http://localhost:3000"));
        assert!(valid_base_url("http://[::1]:3000"));
        assert!(!valid_base_url("http://localhost.evil.example"));
        assert!(!valid_base_url("http://127.0.0.1.attacker.test"));
        assert!(!valid_base_url("https://control.example.com/path"));
        assert!(!valid_base_url("https://user:password@control.example.com"));
        assert!(!valid_base_url(
            "https://control.example.com?next=attacker.test"
        ));
        assert!(!valid_base_url("https://control.example.com:65536"));
        assert!(!valid_base_url("http://192.168.1.10"));
        assert!(!valid_base_url("ftp://control.example.com"));
    }
}
