-- distinguish resume delivery from immutable operator input without another queue
UPDATE {prefix}_pending SET result = json_object(
    'kind', 'delivery', 'correlation_id', correlation_id,
    'result', json(result), 'context_messages', json(COALESCE(context_messages, '[]')));
ALTER TABLE {prefix}_pending RENAME COLUMN result TO payload;
ALTER TABLE {prefix}_pending DROP COLUMN correlation_id;
ALTER TABLE {prefix}_pending DROP COLUMN context_messages;

-- -> retains original JSON tokens, including large integers and array order.
-- Unlike json_extract/coalesce, explicit JSON null is not a missing field.
UPDATE {prefix}_outbox SET payload = json_set(
    json_remove(payload, '$.correlation_id', '$.result', '$.context_messages'),
    '$.payload', json_object(
        'kind', 'delivery', 'correlation_id', json_extract(payload, '$.correlation_id'),
        'result', json(payload -> '$.result'),
        'context_messages', json(COALESCE(payload -> '$.context_messages', '[]'))));

CREATE TRIGGER {prefix}_pending_closed_insert BEFORE INSERT ON {prefix}_pending
WHEN NOT COALESCE(json_valid(NEW.payload) AND json_type(NEW.payload) = 'object' AND (
    (json_extract(NEW.payload, '$.kind') = 'delivery'
     AND json_type(NEW.payload, '$.correlation_id') = 'text'
     AND json_type(NEW.payload, '$.result') IS NOT NULL
     AND json_type(NEW.payload, '$.result') <> 'null'
     AND json_type(NEW.payload, '$.context_messages') = 'array') OR
    (json_extract(NEW.payload, '$.kind') = 'operator'
     AND json_type(NEW.payload, '$.position') = 'object'
     AND json_type(NEW.payload, '$.input') = 'object'
     AND json_extract(NEW.payload, '$.input.kind') IN ('guidance', 'pause')
     AND length(trim(NEW.message_id)) > 0 AND length(trim(NEW.run_id)) > 0
     AND length(trim(NEW.thread_id)) > 0)), 0)
BEGIN SELECT RAISE(ABORT, 'closed pending payload required'); END;
CREATE TRIGGER {prefix}_pending_closed_update BEFORE UPDATE OF payload ON {prefix}_pending
WHEN NOT COALESCE(json_valid(NEW.payload) AND json_type(NEW.payload) = 'object' AND (
    (json_extract(NEW.payload, '$.kind') = 'delivery'
     AND json_type(NEW.payload, '$.correlation_id') = 'text'
     AND json_type(NEW.payload, '$.result') IS NOT NULL
     AND json_type(NEW.payload, '$.result') <> 'null'
     AND json_type(NEW.payload, '$.context_messages') = 'array') OR
    (json_extract(NEW.payload, '$.kind') = 'operator'
     AND json_type(NEW.payload, '$.position') = 'object'
     AND json_type(NEW.payload, '$.input') = 'object'
     AND json_extract(NEW.payload, '$.input.kind') IN ('guidance', 'pause')
     AND length(trim(NEW.message_id)) > 0 AND length(trim(NEW.run_id)) > 0
     AND length(trim(NEW.thread_id)) > 0)), 0)
BEGIN SELECT RAISE(ABORT, 'closed pending payload required'); END;
CREATE TRIGGER {prefix}_outbox_closed_insert BEFORE INSERT ON {prefix}_outbox
WHEN NOT COALESCE(json_valid(NEW.payload) AND json_type(NEW.payload, '$.payload') = 'object' AND (
    (json_extract(NEW.payload, '$.payload.kind') = 'delivery'
     AND json_type(NEW.payload, '$.payload.correlation_id') = 'text'
     AND json_type(NEW.payload, '$.payload.result') IS NOT NULL
     AND json_type(NEW.payload, '$.payload.result') <> 'null'
     AND json_type(NEW.payload, '$.payload.context_messages') = 'array') OR
    (json_extract(NEW.payload, '$.payload.kind') = 'operator'
     AND json_type(NEW.payload, '$.payload.position') = 'object'
     AND json_type(NEW.payload, '$.payload.input') = 'object'
     AND json_extract(NEW.payload, '$.payload.input.kind') IN ('guidance', 'pause')
     AND length(trim(json_extract(NEW.payload, '$.message_id'))) > 0
     AND length(trim(json_extract(NEW.payload, '$.run_id'))) > 0
     AND length(trim(json_extract(NEW.payload, '$.thread_id'))) > 0)), 0)
BEGIN SELECT RAISE(ABORT, 'closed outbox payload required'); END;
CREATE TRIGGER {prefix}_outbox_closed_update BEFORE UPDATE OF payload ON {prefix}_outbox
WHEN NOT COALESCE(json_valid(NEW.payload) AND json_type(NEW.payload, '$.payload') = 'object' AND (
    (json_extract(NEW.payload, '$.payload.kind') = 'delivery'
     AND json_type(NEW.payload, '$.payload.correlation_id') = 'text'
     AND json_type(NEW.payload, '$.payload.result') IS NOT NULL
     AND json_type(NEW.payload, '$.payload.result') <> 'null'
     AND json_type(NEW.payload, '$.payload.context_messages') = 'array') OR
    (json_extract(NEW.payload, '$.payload.kind') = 'operator'
     AND json_type(NEW.payload, '$.payload.position') = 'object'
     AND json_type(NEW.payload, '$.payload.input') = 'object'
     AND json_extract(NEW.payload, '$.payload.input.kind') IN ('guidance', 'pause')
     AND length(trim(json_extract(NEW.payload, '$.message_id'))) > 0
     AND length(trim(json_extract(NEW.payload, '$.run_id'))) > 0
     AND length(trim(json_extract(NEW.payload, '$.thread_id'))) > 0)), 0)
BEGIN SELECT RAISE(ABORT, 'closed outbox payload required'); END;

-- Validate every migrated row in the SAME migration transaction/ledger write.
UPDATE {prefix}_pending SET payload = payload;
UPDATE {prefix}_outbox SET payload = payload;
