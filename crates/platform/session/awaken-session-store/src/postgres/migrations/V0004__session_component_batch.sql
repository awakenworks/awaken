-- One authenticated traversal for all component ranges of a command read.
CREATE FUNCTION {prefix}_session_component_batch(
    session_scope TEXT, session_key TEXT, at_revision BIGINT, document TEXT, requests JSON
) RETURNS JSON
LANGUAGE plpgsql STABLE STRICT
AS $$
DECLARE
    marker JSON := document::json;
    tree_root BYTEA;
    proven BOOLEAN;
    invalid_request BOOLEAN;
    items JSON;
BEGIN
    SELECT EXISTS (
        SELECT 1 FROM json_to_recordset(requests)
          AS q(kind SMALLINT, field TEXT, first_item BIGINT, last_item BIGINT)
        WHERE q.kind IS NULL OR q.field IS NULL OR q.first_item IS NULL OR q.last_item IS NULL
           OR q.first_item < 0 OR q.first_item > q.last_item OR (q.kind, q.field) = (0, 'revision')
    ) INTO invalid_request;
    IF invalid_request THEN RAISE EXCEPTION 'invalid Session component range'; END IF;
    IF NOT {prefix}_session_is_compact(document) THEN
        RETURN COALESCE((
            SELECT json_agg(COALESCE((
                SELECT json_agg(p.value ORDER BY p.item_index, p.slot)
                FROM {prefix}_session_components(marker) p
                WHERE p.kind = q.kind AND p.field = q.field
                  AND p.item_index BETWEEN q.first_item AND q.last_item
            ), '[]'::json) ORDER BY i.ordinality)
            FROM json_array_elements(requests) WITH ORDINALITY i
            CROSS JOIN LATERAL json_to_record(i.value)
              AS q(kind SMALLINT, field TEXT, first_item BIGINT, last_item BIGINT)
        ), '[]'::json);
    END IF;
    tree_root := decode(marker->>'tree', 'hex');
    IF octet_length(tree_root) IS DISTINCT FROM 32
       OR {prefix}_session_revision_digest(session_scope, session_key, at_revision, tree_root)
            IS DISTINCT FROM marker->>'digest'
    THEN RAISE EXCEPTION 'Session component range root is corrupt'; END IF;
    WITH RECURSIVE requested AS MATERIALIZED (
        SELECT i.ordinality, q.*,
            {prefix}_session_component_key(q.kind, q.field, q.first_item, 0::bigint) AS low,
            {prefix}_session_component_key(
                q.kind, q.field, q.last_item, 9223372036854775807::bigint
            ) AS high
        FROM json_array_elements(requests) WITH ORDINALITY i
        CROSS JOIN LATERAL json_to_record(i.value)
          AS q(kind SMALLINT, field TEXT, first_item BIGINT, last_item BIGINT)
    ), path(digest, included) AS (
        SELECT tree_root, ARRAY(SELECT ordinality FROM requested)
        UNION
        SELECT child.digest, child.included
        FROM path parent
        CROSS JOIN LATERAL (
            SELECT n.component_key, n.left_child, n.right_child
            FROM {prefix}_session_digest_node n
            WHERE n.session_id = session_key AND n.digest = parent.digest LIMIT 1
        ) n
        CROSS JOIN LATERAL (
            SELECT n.left_child, ARRAY(SELECT q.ordinality FROM requested q
                WHERE q.ordinality = ANY(parent.included) AND q.low < n.component_key)
            UNION ALL
            SELECT n.right_child, ARRAY(SELECT q.ordinality FROM requested q
                WHERE q.ordinality = ANY(parent.included) AND q.high > n.component_key)
        ) child(digest, included)
        WHERE child.digest <> ''::bytea AND cardinality(child.included) > 0
    ), nodes AS MATERIALIZED (
        SELECT p.digest, p.included, n.component_key, n.leaf, n.left_child, n.right_child
        FROM path p LEFT JOIN LATERAL (
            SELECT n.component_key, n.leaf, n.left_child, n.right_child
            FROM {prefix}_session_digest_node n
            WHERE n.session_id = session_key AND n.digest = p.digest LIMIT 1
        ) n ON TRUE
    ), visible AS MATERIALIZED (
        SELECT DISTINCT ON (p.kind, p.field, p.item_index, p.slot, p.since_revision) p.*,
            {prefix}_session_component_key(p.kind, p.field, p.item_index, p.slot) AS key,
            {prefix}_session_component_digest(
                p.kind, p.field, p.item_index, p.slot, p.since_revision, p.value
            ) AS leaf
        FROM requested q CROSS JOIN LATERAL (
            SELECT p.kind, p.field, p.item_index, p.slot, p.since_revision, p.value
            FROM {prefix}_session_component p
            WHERE p.session_id = session_key AND p.field = q.field
              AND (p.kind = q.kind
                   OR (q.field = 'event_batches' AND q.kind IN (1, 2, 3) AND p.kind IN (1, 2, 3)))
              AND p.item_index BETWEEN q.first_item AND q.last_item
              AND p.since_revision <= at_revision
              AND (p.until_revision IS NULL OR p.until_revision > at_revision)
        ) p
    )
    SELECT NOT EXISTS (
        SELECT 1 FROM nodes n WHERE n.digest IS DISTINCT FROM
            {prefix}_session_node_digest(n.component_key, n.leaf, n.left_child, n.right_child)
    ) AND NOT EXISTS (
        SELECT 1 FROM (
            SELECT n.component_key, n.leaf FROM nodes n
            WHERE EXISTS (SELECT 1 FROM requested q WHERE q.ordinality = ANY(n.included)
                            AND n.component_key BETWEEN q.low AND q.high)
        ) n FULL JOIN (
            SELECT key, sha256(string_agg(leaf, ''::bytea ORDER BY kind, slot)) AS leaf
            FROM visible GROUP BY key
        ) v ON v.key = n.component_key
        WHERE n.leaf IS DISTINCT FROM v.leaf
    ), (SELECT json_agg(COALESCE((
            SELECT json_agg(v.value ORDER BY v.item_index, v.slot) FROM visible v
            WHERE (v.kind, v.field) = (q.kind, q.field)
              AND v.item_index BETWEEN q.first_item AND q.last_item
        ), '[]'::json) ORDER BY q.ordinality) FROM requested q)
    INTO proven, items;
    IF NOT proven THEN RAISE EXCEPTION 'Session component range is corrupt'; END IF;
    RETURN COALESCE(items, '[]'::json);
END
$$;

DROP FUNCTION {prefix}_session_component_range(TEXT, TEXT, BIGINT, TEXT, SMALLINT, TEXT, BIGINT, BIGINT);
CREATE FUNCTION {prefix}_session_component_range(
    session_scope TEXT, session_key TEXT, at_revision BIGINT, document TEXT,
    component_kind SMALLINT, field_name TEXT, first_item BIGINT, last_item BIGINT
) RETURNS JSON
LANGUAGE sql STABLE STRICT
AS $$
    SELECT {prefix}_session_component_batch(
        session_scope, session_key, at_revision, document, json_build_array(json_build_object(
            'kind', component_kind, 'field', field_name, 'first_item', first_item, 'last_item', last_item
        ))
    )->0
$$;
