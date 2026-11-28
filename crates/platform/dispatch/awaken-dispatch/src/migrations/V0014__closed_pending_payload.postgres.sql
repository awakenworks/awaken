-- distinguish resume delivery from immutable operator input without another queue
UPDATE {prefix}_pending SET result = jsonb_build_object(
    'kind', 'delivery', 'correlation_id', correlation_id,
    'result', result, 'context_messages', COALESCE(context_messages, '[]'::jsonb));
ALTER TABLE {prefix}_pending RENAME COLUMN result TO payload;
ALTER TABLE {prefix}_pending DROP COLUMN correlation_id;
ALTER TABLE {prefix}_pending DROP COLUMN context_messages;

UPDATE {prefix}_outbox SET payload =
    (payload - 'correlation_id' - 'result' - 'context_messages') ||
    jsonb_build_object('payload', jsonb_build_object(
        'kind', 'delivery', 'correlation_id', payload -> 'correlation_id',
        'result', payload -> 'result',
        'context_messages', CASE WHEN payload ? 'context_messages'
            THEN payload -> 'context_messages' ELSE '[]'::jsonb END));

-- This is a physical format fence for old opened writers, not a second Serde
-- implementation. Semantic corruption still fails the one typed read codec.
ALTER TABLE {prefix}_pending ADD CONSTRAINT {prefix}_pending_closed_payload CHECK ((
    jsonb_typeof(payload) = 'object' AND (
        (payload ->> 'kind' = 'delivery'
         AND jsonb_typeof(payload -> 'correlation_id') = 'string'
         AND payload ? 'result' AND payload -> 'result' <> 'null'::jsonb
         AND jsonb_typeof(payload -> 'context_messages') = 'array') OR
        (payload ->> 'kind' = 'operator'
         AND jsonb_typeof(payload -> 'position') = 'object'
         AND jsonb_typeof(payload -> 'input') = 'object'
         AND payload -> 'input' ->> 'kind' IN ('guidance', 'pause')
         AND length(trim(message_id)) > 0 AND length(trim(run_id)) > 0
         AND length(trim(thread_id)) > 0)
    )) IS TRUE);
ALTER TABLE {prefix}_outbox ADD CONSTRAINT {prefix}_outbox_closed_payload CHECK ((
    jsonb_typeof(payload) = 'object'
    AND jsonb_typeof(payload -> 'payload') = 'object' AND (
        (payload -> 'payload' ->> 'kind' = 'delivery'
         AND jsonb_typeof(payload -> 'payload' -> 'correlation_id') = 'string'
         AND payload -> 'payload' ? 'result'
         AND payload -> 'payload' -> 'result' <> 'null'::jsonb
         AND jsonb_typeof(payload -> 'payload' -> 'context_messages') = 'array') OR
        (payload -> 'payload' ->> 'kind' = 'operator'
         AND jsonb_typeof(payload -> 'payload' -> 'position') = 'object'
         AND jsonb_typeof(payload -> 'payload' -> 'input') = 'object'
         AND payload -> 'payload' -> 'input' ->> 'kind' IN ('guidance', 'pause')
         AND length(trim(payload ->> 'message_id')) > 0
         AND length(trim(payload ->> 'run_id')) > 0
         AND length(trim(payload ->> 'thread_id')) > 0)
    )) IS TRUE);
