-- scaleway-client state schema, version 2 (design v2, section 3).
-- One append-only table. Version 1 tables and data are not touched.

CREATE TABLE audit (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    at        INTEGER NOT NULL,
    actor     TEXT NOT NULL,      -- agent name or "cli"
    action    TEXT NOT NULL,      -- e.g. "service.deploy", "budget.decision"
    subject   TEXT NOT NULL,      -- stable identifier
    decision  TEXT NOT NULL,      -- "allowed" | "warned" | "throttled" | "rejected" | "done" | "failed"
    detail    TEXT NOT NULL       -- JSON, sanitized, no secrets
);
