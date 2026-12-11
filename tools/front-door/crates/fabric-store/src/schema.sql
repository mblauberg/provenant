CREATE TABLE messages (
 project TEXT NOT NULL, id TEXT NOT NULL, record BLOB NOT NULL,
 PRIMARY KEY(project, id)
) STRICT;
CREATE TABLE delivery_sequences (
 project TEXT PRIMARY KEY, seq INTEGER NOT NULL CHECK(seq >= 0)
) STRICT;
CREATE TABLE deliveries (
 seq INTEGER NOT NULL CHECK(seq > 0),
 project TEXT NOT NULL, message TEXT NOT NULL, recipient TEXT NOT NULL,
 PRIMARY KEY(project, seq),
 UNIQUE(project, message, recipient),
 FOREIGN KEY(project, message) REFERENCES messages(project, id)
) STRICT;
CREATE INDEX inbox ON deliveries(project, recipient, seq);
CREATE TABLE mail_cursors (
 project TEXT NOT NULL, recipient TEXT NOT NULL, seq INTEGER NOT NULL CHECK(seq >= 0),
 PRIMARY KEY(project, recipient)
) STRICT;
CREATE TABLE events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL,
 dedup TEXT, record BLOB NOT NULL, UNIQUE(project, dedup)
) STRICT;
CREATE INDEX event_cursor ON events(project, seq);
CREATE TABLE event_cursors (
 project TEXT NOT NULL, consumer TEXT NOT NULL, seq INTEGER NOT NULL CHECK(seq >= 0),
 PRIMARY KEY(project, consumer)
) STRICT;
CREATE TABLE custody (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 project TEXT NOT NULL, kind TEXT NOT NULL, subject TEXT NOT NULL,
 state TEXT NOT NULL, holder TEXT NOT NULL, chair TEXT, record BLOB NOT NULL,
 UNIQUE(project,kind,subject)
) STRICT;
CREATE INDEX custody_state ON custody(state,seq);
CREATE INDEX custody_holder ON custody(holder,state,seq);
CREATE INDEX custody_chair ON custody(chair,state,seq);
CREATE INDEX custody_project ON custody(project,state,seq);
CREATE TABLE retirements (
 project TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
 pending INTEGER NOT NULL CHECK(pending IN (0,1)), record BLOB NOT NULL,
 PRIMARY KEY(project,id)
) STRICT;
CREATE INDEX retirement_pending ON retirements(project,pending);
CREATE TABLE coordination_operations (
 project TEXT NOT NULL, id TEXT NOT NULL, actor TEXT NOT NULL,
 request BLOB NOT NULL, result BLOB NOT NULL,
 PRIMARY KEY(project,id)
) STRICT;
CREATE TABLE peer_operations (
 project TEXT NOT NULL, id TEXT NOT NULL, actor TEXT NOT NULL,
 digest TEXT NOT NULL,
 phase TEXT NOT NULL CHECK(phase IN ('prepared','sent','unknown','committed')),
 request BLOB NOT NULL, response BLOB,
 PRIMARY KEY(project,id),
 CHECK((phase='committed' AND response IS NOT NULL)
    OR (phase<>'committed' AND response IS NULL))
) STRICT;
CREATE TABLE run_event_cursors (
 project TEXT NOT NULL, host TEXT NOT NULL,
 sequence INTEGER NOT NULL CHECK(sequence >= 0),
 PRIMARY KEY(project,host)
) STRICT;
PRAGMA user_version=20;
