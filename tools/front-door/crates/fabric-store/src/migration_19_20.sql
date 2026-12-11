-- Retire the human inbox. Its tables and indexes go (dropping a table drops
-- its indexes); child tables first so the foreign keys stay satisfied. IF
-- EXISTS because the current base has already retired them, while a v19 store
-- still has them.
DROP TABLE IF EXISTS human_answer_outbox;
DROP TABLE IF EXISTS human_answers;
DROP TABLE IF EXISTS human_request_history;
DROP TABLE IF EXISTS human_requests;
-- Replay rows for the retired operation tag: asks, answers, closures,
-- acknowledgements and the pre-control steer/chair-message rows. A row is only
-- readable by replaying the same frozen request, so dropping them loses no
-- authoritative state.
DELETE FROM coordination_operations
WHERE json_valid(CAST(request AS TEXT))
  AND json_extract(CAST(request AS TEXT), '$[0]') = 'human_inbox_v1';
-- Uncommitted peer sends of the retired frames. A committed row keeps its
-- response for the receipt read; the action it names no longer decodes.
DELETE FROM peer_operations
WHERE phase <> 'committed'
  AND json_valid(CAST(request AS TEXT))
  AND json_extract(CAST(request AS TEXT), '$.action.action') IN ('inbox', 'console_inbox');
