CREATE TABLE moderation_cases (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    guild_id TEXT NOT NULL,
    target_user_id TEXT NOT NULL,
    moderator_id TEXT NOT NULL,
    action_type TEXT NOT NULL
        CHECK (action_type IN ('jail', 'unjail', 'jail_expired', 'warning', 'timeout')),
    reason TEXT,
    status TEXT NOT NULL
        CHECK (status IN ('active', 'completed', 'expired', 'failed')),
    created_at TEXT NOT NULL DEFAULT
        (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at TEXT,
    jail_record_id INTEGER UNIQUE,
    related_case_id INTEGER,
    FOREIGN KEY (jail_record_id) REFERENCES jail_records(id) ON DELETE SET NULL,
    FOREIGN KEY (related_case_id) REFERENCES moderation_cases(id) ON DELETE SET NULL
);

CREATE INDEX idx_moderation_cases_guild_target
ON moderation_cases(guild_id, target_user_id, created_at DESC, id DESC);

CREATE INDEX idx_moderation_cases_guild_created
ON moderation_cases(guild_id, created_at DESC, id DESC);

CREATE INDEX idx_moderation_cases_related
ON moderation_cases(related_case_id);

CREATE TABLE moderation_case_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    case_id INTEGER NOT NULL,
    actor_id TEXT,
    event_type TEXT NOT NULL,
    details TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT
        (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    FOREIGN KEY (case_id) REFERENCES moderation_cases(id) ON DELETE CASCADE
);

CREATE INDEX idx_case_events_timeline
ON moderation_case_events(case_id, created_at, id);

CREATE TABLE moderation_case_notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    case_id INTEGER NOT NULL,
    actor_id TEXT NOT NULL,
    note TEXT NOT NULL CHECK (length(trim(note)) > 0),
    created_at TEXT NOT NULL DEFAULT
        (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    FOREIGN KEY (case_id) REFERENCES moderation_cases(id) ON DELETE CASCADE
);

CREATE INDEX idx_case_notes_timeline
ON moderation_case_notes(case_id, created_at, id);

INSERT INTO moderation_cases (
    guild_id,
    target_user_id,
    moderator_id,
    action_type,
    reason,
    status,
    created_at,
    expires_at,
    jail_record_id
)
SELECT
    guild_id,
    user_id,
    moderator_id,
    'jail',
    reason,
    CASE status
        WHEN 'active' THEN 'active'
        WHEN 'expired' THEN 'expired'
        ELSE 'completed'
    END,
    jailed_at,
    release_at,
    id
FROM jail_records;

INSERT INTO moderation_case_events (case_id, actor_id, event_type, details, created_at)
SELECT id, moderator_id, 'created', COALESCE(reason, ''), created_at
FROM moderation_cases
WHERE action_type = 'jail';

INSERT INTO moderation_case_events (case_id, actor_id, event_type, details, created_at)
SELECT
    cases.id,
    records.released_by,
    CASE records.status WHEN 'expired' THEN 'expired' ELSE 'released' END,
    '',
    records.released_at
FROM moderation_cases AS cases
JOIN jail_records AS records ON records.id = cases.jail_record_id
WHERE records.status != 'active'
  AND records.released_at IS NOT NULL;

INSERT INTO moderation_cases (
    guild_id,
    target_user_id,
    moderator_id,
    action_type,
    status,
    created_at,
    related_case_id
)
SELECT
    records.guild_id,
    records.user_id,
    COALESCE(records.released_by, 'SYSTEM'),
    CASE records.status WHEN 'expired' THEN 'jail_expired' ELSE 'unjail' END,
    'completed',
    records.released_at,
    jail_case.id
FROM jail_records AS records
JOIN moderation_cases AS jail_case ON jail_case.jail_record_id = records.id
WHERE records.status != 'active'
  AND records.released_at IS NOT NULL;

INSERT INTO moderation_case_events (case_id, actor_id, event_type, details, created_at)
SELECT id, moderator_id, 'created', '', created_at
FROM moderation_cases
WHERE action_type IN ('unjail', 'jail_expired');
