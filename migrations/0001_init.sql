-- scaleway-client state schema, version 1 (CAT-04).
-- Records are stored as sanitized JSON documents next to the columns that
-- are queried or constrained. No secret is ever written here (INV-5).

CREATE TABLE environments (
    id          TEXT NOT NULL,
    revision    INTEGER NOT NULL,
    json        TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (id, revision)
);

CREATE TABLE artifacts (
    provider_id TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    protected   INTEGER NOT NULL,
    state       TEXT NOT NULL,
    json        TEXT NOT NULL
);

CREATE TABLE deployments (
    id          TEXT PRIMARY KEY,
    environment TEXT NOT NULL,
    revision    INTEGER NOT NULL,
    profile     TEXT NOT NULL,
    project     TEXT NOT NULL,
    state       TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    json        TEXT NOT NULL
);
CREATE INDEX deployments_env ON deployments (environment, state);

CREATE TABLE attempts (
    id            TEXT PRIMARY KEY,
    deployment_id TEXT NOT NULL REFERENCES deployments (id),
    seq           INTEGER NOT NULL,
    state         TEXT NOT NULL,
    json          TEXT NOT NULL,
    UNIQUE (deployment_id, seq)
);

CREATE TABLE resources (
    attempt_id TEXT NOT NULL REFERENCES attempts (id),
    kind       TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    class      TEXT NOT NULL,
    status     TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (attempt_id, kind, provider_id)
);

-- Intent is written before each remote mutation; the outcome right after.
CREATE TABLE journal (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    deployment_id   TEXT NOT NULL REFERENCES deployments (id),
    attempt_id      TEXT NOT NULL REFERENCES attempts (id),
    kind            TEXT NOT NULL,
    scope           TEXT NOT NULL,
    marker          TEXT NOT NULL,
    idempotency_key TEXT,
    target_kind     TEXT,
    target_id       TEXT,
    status          TEXT NOT NULL,
    resource_kind   TEXT,
    resource_id     TEXT,
    detail          TEXT,
    created_at      INTEGER NOT NULL,
    completed_at    INTEGER
);
CREATE INDEX journal_attempt ON journal (attempt_id);

CREATE TABLE operations (
    id                TEXT PRIMARY KEY,
    client_request_id TEXT NOT NULL UNIQUE,
    kind              TEXT NOT NULL,
    outcome           TEXT NOT NULL,
    cancel_requested  INTEGER NOT NULL DEFAULT 0,
    started_at        INTEGER NOT NULL,
    json              TEXT NOT NULL
);

CREATE TABLE leases (
    key         TEXT PRIMARY KEY,
    holder      TEXT NOT NULL,
    acquired_at INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
);

-- Small durable documents: monitor state, optimization plans, cost
-- summaries that outlive their deployment (FIN-06, FIN-07).
CREATE TABLE documents (
    kind       TEXT NOT NULL,
    key        TEXT NOT NULL,
    json       TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, key)
);
