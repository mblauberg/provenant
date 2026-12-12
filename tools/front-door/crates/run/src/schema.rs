provenant_sqlite::Schema {
    sql: include_str!("schema.sql"),
    version: crate::RUN_STORE_SCHEMA_VERSION,
    migrations: &[
        provenant_sqlite::Migration {
            from: 12,
            to: 13,
            sql: include_str!("migration_12_13.sql"),
        },
        provenant_sqlite::Migration {
            from: 13,
            to: 14,
            sql: include_str!("migration_13_14.sql"),
        },
        provenant_sqlite::Migration {
            from: 14,
            to: 15,
            sql: include_str!("migration_14_15.sql"),
        },
        provenant_sqlite::Migration {
            from: 15,
            to: 16,
            sql: include_str!("migration_15_16.sql"),
        },
        provenant_sqlite::Migration {
            from: 16,
            to: 17,
            sql: include_str!("migration_16_17.sql"),
        },
        provenant_sqlite::Migration {
            from: 17,
            to: 18,
            sql: include_str!("migration_17_18.sql"),
        },
    ],
    steps: &[
        provenant_sqlite::Step {
            minor: 3,
            kind: provenant_sqlite::StepKind::Table {
                name: "steer_intents",
                sql: "CREATE TABLE IF NOT EXISTS steer_intents (sequence INTEGER PRIMARY KEY AUTOINCREMENT, attempt TEXT NOT NULL REFERENCES attempts(id), operation TEXT NOT NULL UNIQUE, digest TEXT NOT NULL, record BLOB NOT NULL CHECK(length(record)<=32768), resolved INTEGER NOT NULL DEFAULT 0 CHECK(resolved IN (0,1))) STRICT",
            },
        },
        provenant_sqlite::Step {
            minor: 3,
            kind: provenant_sqlite::StepKind::Index {
                name: "steer_attempts",
                sql: "CREATE INDEX IF NOT EXISTS steer_attempts ON steer_intents(attempt,sequence)",
            },
        },
        provenant_sqlite::Step {
            minor: 3,
            kind: provenant_sqlite::StepKind::Table {
                name: "provider_session_ready",
                sql: "CREATE TABLE IF NOT EXISTS provider_session_ready (attempt TEXT PRIMARY KEY REFERENCES attempts(id), generation INTEGER NOT NULL CHECK(generation>0), route_digest TEXT NOT NULL CHECK(length(route_digest)=71 AND substr(route_digest,1,7)='sha256:' AND substr(route_digest,8) NOT GLOB '*[^0-9a-f]*'), session TEXT CHECK(session IS NULL OR length(session)>0), provider_boot TEXT NOT NULL CHECK(length(provider_boot)>0), provider_pid INTEGER NOT NULL CHECK(provider_pid>0), provider_start INTEGER NOT NULL CHECK(provider_start>0), identity_conflict INTEGER NOT NULL DEFAULT 0 CHECK(identity_conflict IN (0,1)), terminal_confirmed INTEGER NOT NULL DEFAULT 0 CHECK(terminal_confirmed IN (0,1)), CHECK(session IS NOT NULL OR identity_conflict=1)) STRICT",
            },
        },
        provenant_sqlite::Step {
            minor: 3,
            kind: provenant_sqlite::StepKind::Table {
                name: "steer_continuations",
                sql: "CREATE TABLE IF NOT EXISTS steer_continuations (attempt TEXT PRIMARY KEY REFERENCES attempts(id), state TEXT NOT NULL CHECK(state IN ('admitted','resumed','not_continued')), cause TEXT CHECK(cause IN ('session_unavailable','session_mismatch','session_proof_incomplete','terminal_stop','continuation_refused')), successor TEXT, live_ack INTEGER NOT NULL DEFAULT 0 CHECK(live_ack IN (0,1)), terminal_final INTEGER NOT NULL DEFAULT 0 CHECK(terminal_final IN (0,1)), CHECK((state='admitted' AND cause IS NULL AND successor IS NOT NULL AND live_ack=0 AND terminal_final=0) OR (state='resumed' AND cause IS NULL AND successor IS NOT NULL AND (live_ack=1 OR terminal_final=1)) OR (state='not_continued' AND cause IS NOT NULL AND (successor IS NOT NULL OR terminal_final=1)))) STRICT",
            },
        },
        provenant_sqlite::Step {
            minor: 3,
            kind: provenant_sqlite::StepKind::Table {
                name: "continuation_expectations",
                sql: "CREATE TABLE IF NOT EXISTS continuation_expectations (attempt TEXT PRIMARY KEY REFERENCES attempts(id), session TEXT NOT NULL CHECK(length(session)>0 AND length(session)<=4096), route_digest TEXT NOT NULL CHECK(length(route_digest)=71 AND substr(route_digest,1,7)='sha256:' AND substr(route_digest,8) NOT GLOB '*[^0-9a-f]*')) STRICT",
            },
        },
    ],
}
