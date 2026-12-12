DROP TRIGGER immutable_terminal_update;
ALTER TABLE attempts DROP COLUMN sealed;
ALTER TABLE attempts DROP COLUMN repository;
ALTER TABLE attempts DROP COLUMN head;
CREATE TRIGGER immutable_terminal_update
 BEFORE UPDATE OF rowid,oid,_rowid_,sequence,id,project,graph,node,attempt,digest,actor,operation,number,continues,refused,revision,terminal,record ON attempts
 WHEN OLD.terminal=1
 BEGIN SELECT RAISE(ABORT,'terminal attempt is immutable'); END;
PRAGMA user_version=18;
