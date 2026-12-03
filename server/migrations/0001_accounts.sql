-- Player accounts and their sign-in sessions.

CREATE TABLE players (
    id            uuid PRIMARY KEY,
    login         text NOT NULL UNIQUE,  -- always lowercase
    password_hash text NOT NULL,         -- bcrypt, never the password itself
    created_at    timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    token_hash bytea PRIMARY KEY,        -- SHA-256 of the token; the token itself is only on the device
    player_id  uuid NOT NULL REFERENCES players (id) ON DELETE CASCADE,
    expires_at timestamptz NOT NULL
);
CREATE INDEX sessions_player_id ON sessions (player_id);
CREATE INDEX sessions_expires_at ON sessions (expires_at);

-- Accounts made by the old Nakama server live in its "users" table in this same database.
-- Copy them once, keeping their ids and bcrypt hashes, so old passwords keep working.
DO $$
BEGIN
    IF to_regclass('public.users') IS NOT NULL THEN
        INSERT INTO players (id, login, password_hash, created_at)
        SELECT id, username, convert_from(password, 'UTF8'), create_time
        FROM users
        WHERE password IS NOT NULL AND username <> ''
        ON CONFLICT DO NOTHING;
    END IF;
END $$;
