-- Durable state for the optional website control plane. The bot remains
-- functional with the integration disabled; pending writes are retained.
CREATE TABLE website_sync_guilds (
    guild_id TEXT PRIMARY KEY
);

CREATE TABLE control_plane_state (
    guild_id TEXT PRIMARY KEY,
    applied_revision INTEGER NOT NULL DEFAULT 0 CHECK (applied_revision >= 0),
    last_config_json TEXT NOT NULL DEFAULT '{"prisonerRoleId":null,"moderatorRoleId":null,"jailChannelId":null,"logsChannelId":null,"autoReleaseEnabled":true,"quarantineEnabled":false,"quarantineModules":{"dangerous_role_add":true,"dangerous_role_remove":true,"role_permission_escalation":true,"channel_permission_escalation":true,"jailed_role_changes":true,"channel_deletion":true,"webhook_raid":true}}',
    last_sync_at TEXT,
    last_error TEXT,
    applying_remote INTEGER NOT NULL DEFAULT 0 CHECK (applying_remote IN (0, 1))
);

CREATE TABLE control_plane_outbox (
    guild_id TEXT PRIMARY KEY,
    base_revision INTEGER NOT NULL DEFAULT 0 CHECK (base_revision >= 0),
    base_config_json TEXT NOT NULL,
    config_json TEXT NOT NULL,
    change_seq INTEGER NOT NULL DEFAULT 1 CHECK (change_seq > 0),
    queued_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_error TEXT
);

CREATE TABLE control_plane_cursor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    sequence INTEGER NOT NULL DEFAULT 0 CHECK (sequence >= 0)
);
INSERT INTO control_plane_cursor (id, sequence) VALUES (1, 0);

-- Config rows are coalesced per guild. The baseline is the last revision the
-- bot applied; subsequent local edits replace only the pending full snapshot.
CREATE TRIGGER control_plane_guild_config_insert
AFTER INSERT ON guild_configs
WHEN COALESCE((SELECT applying_remote FROM control_plane_state WHERE guild_id = NEW.guild_id), 0) = 0
BEGIN
    INSERT INTO control_plane_outbox
        (guild_id, base_revision, base_config_json, config_json, change_seq, queued_at)
    VALUES (
        NEW.guild_id,
        COALESCE((SELECT applied_revision FROM control_plane_state WHERE guild_id = NEW.guild_id), 0),
        COALESCE((SELECT last_config_json FROM control_plane_state WHERE guild_id = NEW.guild_id), '{"prisonerRoleId":null,"moderatorRoleId":null,"jailChannelId":null,"logsChannelId":null,"autoReleaseEnabled":true,"quarantineEnabled":false,"quarantineModules":{"dangerous_role_add":true,"dangerous_role_remove":true,"role_permission_escalation":true,"channel_permission_escalation":true,"jailed_role_changes":true,"channel_deletion":true,"webhook_raid":true}}'),
        json_object(
            'prisonerRoleId', NEW.prisoner_role_id,
            'moderatorRoleId', NEW.moderator_role_id,
            'jailChannelId', NEW.jail_channel_id,
            'logsChannelId', NEW.logs_channel_id,
            'autoReleaseEnabled', json(CASE WHEN NEW.auto_release_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineEnabled', json(CASE WHEN NEW.quarantine_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineModules', json_object(
                'dangerous_role_add', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'dangerous_role_add'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'dangerous_role_remove', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'dangerous_role_remove'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'role_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'role_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'channel_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'jailed_role_changes', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'jailed_role_changes'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_deletion', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'channel_deletion'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'webhook_raid', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'webhook_raid'), 1) <> 0 THEN 'true' ELSE 'false' END)
            )
        ),
        1,
        strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    )
    ON CONFLICT(guild_id) DO UPDATE SET
        config_json = excluded.config_json,
        change_seq = control_plane_outbox.change_seq + 1,
        queued_at = excluded.queued_at,
        last_error = NULL;
END;

CREATE TRIGGER control_plane_guild_config_update
AFTER UPDATE OF prisoner_role_id, moderator_role_id, jail_channel_id, logs_channel_id, auto_release_enabled, quarantine_enabled ON guild_configs
WHEN COALESCE((SELECT applying_remote FROM control_plane_state WHERE guild_id = NEW.guild_id), 0) = 0
BEGIN
    INSERT INTO control_plane_outbox
        (guild_id, base_revision, base_config_json, config_json, change_seq, queued_at)
    VALUES (
        NEW.guild_id,
        COALESCE((SELECT applied_revision FROM control_plane_state WHERE guild_id = NEW.guild_id), 0),
        COALESCE((SELECT last_config_json FROM control_plane_state WHERE guild_id = NEW.guild_id), '{"prisonerRoleId":null,"moderatorRoleId":null,"jailChannelId":null,"logsChannelId":null,"autoReleaseEnabled":true,"quarantineEnabled":false,"quarantineModules":{"dangerous_role_add":true,"dangerous_role_remove":true,"role_permission_escalation":true,"channel_permission_escalation":true,"jailed_role_changes":true,"channel_deletion":true,"webhook_raid":true}}'),
        json_object(
            'prisonerRoleId', NEW.prisoner_role_id,
            'moderatorRoleId', NEW.moderator_role_id,
            'jailChannelId', NEW.jail_channel_id,
            'logsChannelId', NEW.logs_channel_id,
            'autoReleaseEnabled', json(CASE WHEN NEW.auto_release_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineEnabled', json(CASE WHEN NEW.quarantine_enabled <> 0 THEN 'true' ELSE 'false' END),
            'quarantineModules', json_object(
                'dangerous_role_add', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'dangerous_role_add'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'dangerous_role_remove', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'dangerous_role_remove'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'role_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'role_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_permission_escalation', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'channel_permission_escalation'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'jailed_role_changes', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'jailed_role_changes'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'channel_deletion', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'channel_deletion'), 1) <> 0 THEN 'true' ELSE 'false' END),
                'webhook_raid', json(CASE WHEN COALESCE((SELECT enabled FROM quarantine_modules WHERE guild_id = NEW.guild_id AND module_key = 'webhook_raid'), 1) <> 0 THEN 'true' ELSE 'false' END)
            )
        ),
        1,
        strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    )
    ON CONFLICT(guild_id) DO UPDATE SET
        config_json = excluded.config_json,
        change_seq = control_plane_outbox.change_seq + 1,
        queued_at = excluded.queued_at,
        last_error = NULL;
END;

CREATE TRIGGER control_plane_quarantine_module_insert
AFTER INSERT ON quarantine_modules
WHEN COALESCE((SELECT applying_remote FROM control_plane_state WHERE guild_id = NEW.guild_id), 0) = 0
BEGIN
    UPDATE guild_configs SET quarantine_enabled = quarantine_enabled WHERE guild_id = NEW.guild_id;
END;

CREATE TRIGGER control_plane_quarantine_module_update
AFTER UPDATE OF enabled ON quarantine_modules
WHEN COALESCE((SELECT applying_remote FROM control_plane_state WHERE guild_id = NEW.guild_id), 0) = 0
BEGIN
    UPDATE guild_configs SET quarantine_enabled = quarantine_enabled WHERE guild_id = NEW.guild_id;
END;
