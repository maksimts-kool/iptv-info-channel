-- Mirror (variant) sources: a source may mirror a primary source, reusing its
-- curated channel rows (names, categories, enabled flags, per-user overrides,
-- stats) while supplying its own stream URLs/attributes for matched channels.
-- Channels unique to the mirror still live in `channels` with
-- `source_id = mirror_id` and are only served to customers routed to it.

ALTER TABLE sources
    ADD COLUMN mirror_of TEXT REFERENCES sources (id) ON DELETE RESTRICT;

CREATE TABLE channel_streams (
    source_id  TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    url        TEXT NOT NULL DEFAULT '',
    attrs      JSONB NOT NULL DEFAULT '{}',
    extras     JSONB NOT NULL DEFAULT '[]',
    missing    BOOLEAN NOT NULL DEFAULT FALSE,
    sort       BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (source_id, channel_id)
);
CREATE INDEX channel_streams_channel ON channel_streams (channel_id);

-- Per-plan and per-customer source substitutions: maps primary source id ->
-- selected source id (either a mirror of that primary, or on a customer row
-- the primary id itself to override a plan's mirror choice).
ALTER TABLE plans
    ADD COLUMN source_overrides JSONB NOT NULL DEFAULT '{}';

ALTER TABLE users
    ADD COLUMN source_overrides JSONB NOT NULL DEFAULT '{}';
