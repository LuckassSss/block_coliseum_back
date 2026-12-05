-- Game progress of signed-in players: the server owns it, the phone keeps a copy to show.
-- The rules (prices, rewards, quests) are in src/sim/content.json, not here.
-- Every table hangs off players with ON DELETE CASCADE: deleting an account deletes it all.

-- One row per player, made on the first request that needs it.
CREATE TABLE profiles (
    player_id     uuid PRIMARY KEY REFERENCES players (id) ON DELETE CASCADE,
    coins         bigint NOT NULL DEFAULT 0 CHECK (coins >= 0),  -- the balance after the last ledger row
    gems          bigint NOT NULL DEFAULT 0 CHECK (gems >= 0),
    beaten        integer NOT NULL DEFAULT 0 CHECK (beaten >= 0), -- also the next stage to play
    main_claimed  integer NOT NULL DEFAULT 0 CHECK (main_claimed >= 0),
    mission_tiers jsonb NOT NULL DEFAULT '{}',  -- mission stat -> tiers claimed
    stats         jsonb NOT NULL DEFAULT '{}',  -- lifetime counters: played, won, lines, ...
    deck          jsonb NOT NULL DEFAULT '[]',  -- a look id per shape; [] = all Default
    board_skin    text NOT NULL DEFAULT 'arena',
    daily_date    date,                         -- the UTC day `daily` was picked for
    daily         jsonb NOT NULL DEFAULT '[]',  -- today's quests: [{i, progress, claimed}]
    daily_bonus   boolean NOT NULL DEFAULT false,
    imported_at   timestamptz,                  -- when the phone's local progress was taken (once)
    version       bigint NOT NULL DEFAULT 0,    -- +1 on every change
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now()
);

-- Every coin or gem change, one row each, with the balances after it. The reason names
-- what paid or cost: stage:12, replay:12:<report id>, main:3, daily:2026-12-06:1,
-- daily_bonus:2026-12-06, mission:lines:2, buy:glacier@7, import. Unique per player, so
-- a reward or a purchase sent twice happens once.
CREATE TABLE ledger (
    id          bigserial PRIMARY KEY,
    player_id   uuid NOT NULL REFERENCES players (id) ON DELETE CASCADE,
    reason      text NOT NULL,
    coins       bigint NOT NULL DEFAULT 0,
    gems        bigint NOT NULL DEFAULT 0,
    coins_after bigint NOT NULL CHECK (coins_after >= 0),
    gems_after  bigint NOT NULL CHECK (gems_after >= 0),
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (player_id, reason),
    CHECK (coins <> 0 OR gems <> 0)
);

-- Skins a player collected: block items "look@shape" and board ids. The starter skins
-- (content.json default_owned) are owned by everyone and aren't stored.
CREATE TABLE owned_items (
    player_id  uuid NOT NULL REFERENCES players (id) ON DELETE CASCADE,
    item       text NOT NULL,
    source     text NOT NULL CHECK (source IN ('buy', 'reward', 'import')),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (player_id, item)
);

-- Campaign match reports already applied, by the random id the phone gave each one, so a
-- report sent twice counts once. The numbers stay for checking odd progress later.
CREATE TABLE reports (
    player_id  uuid NOT NULL REFERENCES players (id) ON DELETE CASCADE,
    id         uuid NOT NULL,
    stage      integer NOT NULL,
    won        boolean NOT NULL,
    score      bigint NOT NULL,
    lines      integer NOT NULL,
    sent       integer NOT NULL,
    quads      integer NOT NULL,
    skills     integer NOT NULL,
    seconds    real NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (player_id, id)
);
