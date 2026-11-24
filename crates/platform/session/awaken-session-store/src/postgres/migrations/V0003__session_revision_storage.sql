-- The existing revision and replay-point keys remain the historical coordinates.
-- Each component has one row per distinct value during a contiguous revision range.
CREATE TABLE {prefix}_session_component (
    session_id TEXT NOT NULL REFERENCES {prefix}_session(session_id) ON DELETE CASCADE,
    kind SMALLINT NOT NULL,
    field TEXT NOT NULL,
    item_index BIGINT NOT NULL,
    slot BIGINT NOT NULL,
    since_revision BIGINT NOT NULL CHECK (since_revision > 0),
    until_revision BIGINT CHECK (until_revision > since_revision),
    value JSON NOT NULL,
    PRIMARY KEY (session_id, kind, field, item_index, slot, since_revision)
);
CREATE UNIQUE INDEX {prefix}_session_component_current
    ON {prefix}_session_component(session_id, field, item_index, kind, slot)
    WHERE until_revision IS NULL;
CREATE INDEX {prefix}_session_component_history
    ON {prefix}_session_component(session_id, since_revision, until_revision);
CREATE INDEX {prefix}_session_component_close
    ON {prefix}_session_component(session_id, until_revision)
    WHERE until_revision IS NOT NULL;

-- A revision points to an ordered tree of component identities and hashes.
-- A new revision shares unaffected subtrees, including when old revisions
-- are still retained. Only the component table owns the payload.
CREATE TABLE {prefix}_session_digest_node (
    session_id TEXT NOT NULL REFERENCES {prefix}_session(session_id) ON DELETE CASCADE,
    digest BYTEA NOT NULL,
    component_key BYTEA NOT NULL,
    leaf BYTEA NOT NULL,
    left_child BYTEA NOT NULL,
    right_child BYTEA NOT NULL,
    created_revision BIGINT NOT NULL,
    PRIMARY KEY (session_id, digest)
);
CREATE INDEX {prefix}_session_digest_node_created
    ON {prefix}_session_digest_node(session_id, created_revision);

-- Additive install: compatible readers must be deployed before the operational
-- data rewrite. Only the migration owner changes this persistent writer fence.
CREATE TABLE {prefix}_session_storage_format (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    compact BOOLEAN NOT NULL
);
INSERT INTO {prefix}_session_storage_format VALUES (TRUE, FALSE);

-- The same closed layout drives splitting and reassembly. Ordinary fields are
-- stored once per change; the retained vectors are stored by stable item_index.
CREATE FUNCTION {prefix}_session_component_array(field_name TEXT) RETURNS TEXT
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT CASE field_name
        WHEN 'event_batches' THEN ''
        WHEN 'active_activity_epochs' THEN ''
        WHEN 'closed_runtime_intervals' THEN ''
        WHEN 'update_history' THEN 'facts'
        WHEN 'run_activities' THEN 'records'
        WHEN 'running_interval' THEN 'observations'
        WHEN 'budget' THEN 'reach_transitions'
    END
$$;

-- JSON, rather than JSONB, preserves numeric spellings inside facts. A
-- protocol payload like 1e18 must not hydrate as an integer and change its
-- Rust type or fingerprint.
CREATE FUNCTION {prefix}_session_json_field(object_value JSON, field_name TEXT, replacement JSON)
RETURNS JSON
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT json_object_agg(input.key, input.value)
    FROM (
        SELECT f.key, f.value
        FROM json_each(
            CASE WHEN json_typeof(object_value) = 'object' THEN object_value ELSE '{}'::json END
        ) f
        WHERE f.key <> field_name
        UNION ALL SELECT field_name, replacement
    ) input
$$;

CREATE FUNCTION {prefix}_session_components(document JSON)
RETURNS TABLE(kind SMALLINT, field TEXT, item_index BIGINT, slot BIGINT, value JSON)
LANGUAGE sql IMMUTABLE STRICT
AS $$
    WITH fields AS MATERIALIZED (
        SELECT f.key, f.value, {prefix}_session_component_array(f.key) AS array_key
        FROM json_each(CASE WHEN document->'format' IS NULL
                             THEN document ELSE document->'aggregate' END) f
    ), arrays AS MATERIALIZED (
        SELECT f.key, f.array_key, a.value AS items
        FROM fields f
        CROSS JOIN LATERAL (
            SELECT CASE WHEN f.array_key = '' THEN f.value ELSE f.value->f.array_key END
        ) a(value)
        WHERE json_typeof(a.value) = 'array'
    ), items AS MATERIALIZED (
        SELECT a.key,
            CASE WHEN a.key = 'active_activity_epochs' THEN i.value::text::bigint
                 WHEN a.key = 'run_activities' THEN (i.value->>'activity_epoch')::bigint
                 ELSE i.ordinality END AS item_index,
            i.value
        FROM arrays a
        CROSS JOIN LATERAL json_array_elements(a.items) WITH ORDINALITY i
    ), entries AS MATERIALIZED (
        SELECT i.item_index, e.ordinality AS slot, e.value
        FROM items i
        CROSS JOIN LATERAL json_array_elements(
            CASE WHEN i.key = 'event_batches' AND json_typeof(i.value->'events') = 'array'
                 THEN i.value->'events' ELSE '[]'::json END
        ) WITH ORDINALITY e
    )
    SELECT 0::smallint, f.key, 0::bigint, 0::bigint,
        CASE WHEN a.key IS NULL THEN f.value
             WHEN a.array_key = '' THEN '[]'::json
             ELSE {prefix}_session_json_field(f.value, a.array_key, '[]'::json)
        END
    FROM fields f LEFT JOIN arrays a ON a.key = f.key
    UNION ALL
    SELECT 1::smallint, i.key, i.item_index, 0::bigint,
        CASE WHEN i.key = 'event_batches' AND json_typeof(i.value->'events') = 'array'
             THEN {prefix}_session_json_field(i.value, 'events', '[]'::json)
             ELSE i.value
        END
    FROM items i
    UNION ALL
    SELECT 2::smallint, 'event_batches', e.item_index, e.slot,
        CASE WHEN json_typeof(e.value) = 'object' AND e.value->'event' IS NOT NULL THEN
            COALESCE((SELECT json_object_agg(f.key, f.value) FROM json_each(e.value) f
                      WHERE f.key <> 'event'), '{}'::json)
        ELSE e.value END
    FROM entries e
    UNION ALL
    SELECT 3::smallint, 'event_batches', e.item_index, e.slot, e.value->'event'
    FROM entries e
    WHERE json_typeof(e.value) = 'object' AND e.value->'event' IS NOT NULL
    UNION ALL
    SELECT 4::smallint, '', 0::bigint, 0::bigint, COALESCE(document->'format', 'null'::json)
$$;

CREATE FUNCTION {prefix}_session_is_compact(document TEXT) RETURNS BOOLEAN
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT starts_with(document, '{"format":"awaken.session.compact.v1",')
$$;

-- The leaf commits to the persisted JSON bytes, including numeric spelling.
-- Fixed-width fields and a byte length make the input unambiguous.
CREATE FUNCTION {prefix}_session_component_digest(
    component_kind SMALLINT, field_name TEXT, item_index BIGINT, slot BIGINT,
    since_revision BIGINT, component_value JSON
) RETURNS BYTEA
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT sha256(int2send(component_kind) || int4send(octet_length(field_name))
        || convert_to(field_name, 'UTF8') || int8send(item_index) || int8send(slot)
        || int8send(since_revision) || convert_to(component_value::text, 'UTF8'))
$$;

CREATE FUNCTION {prefix}_session_revision_digest(
    session_scope TEXT, session_key TEXT, at_revision BIGINT, component_digests BYTEA
) RETURNS TEXT
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT encode(sha256(convert_to('awaken.session.components.v1', 'UTF8')
        || int4send(octet_length(session_scope)) || convert_to(session_scope, 'UTF8')
        || int4send(octet_length(session_key)) || convert_to(session_key, 'UTF8')
        || int8send(at_revision) || component_digests), 'hex')
$$;

CREATE FUNCTION {prefix}_session_component_key(
    component_kind SMALLINT, field_name TEXT, item_index BIGINT, slot BIGINT
) RETURNS BYTEA
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT int2send(CASE WHEN field_name = 'event_batches' AND component_kind IN (1, 2, 3)
                        THEN 1::smallint ELSE component_kind END)
           || convert_to(field_name, 'UTF8') || '\x00'::bytea || int8send(item_index)
           || int8send(CASE WHEN field_name = 'event_batches' AND component_kind IN (1, 2, 3)
                           THEN 0::bigint ELSE slot END)
$$;

CREATE FUNCTION {prefix}_session_node_digest(
    component_key BYTEA, leaf BYTEA, left_child BYTEA, right_child BYTEA
) RETURNS BYTEA
LANGUAGE sql IMMUTABLE STRICT
AS $$
    SELECT sha256(int4send(octet_length(component_key)) || component_key || leaf
        || int4send(octet_length(left_child)) || left_child || right_child)
$$;

CREATE FUNCTION {prefix}_session_read_digest_node(session_key TEXT, root BYTEA)
RETURNS {prefix}_session_digest_node
LANGUAGE plpgsql STABLE STRICT
AS $$
DECLARE
    node {prefix}_session_digest_node;
BEGIN
    SELECT * INTO STRICT node
    FROM {prefix}_session_digest_node WHERE session_id = session_key AND digest = root;
    IF {prefix}_session_node_digest(
        node.component_key, node.leaf, node.left_child, node.right_child
    ) <> root THEN
        RAISE EXCEPTION 'Session history digest node is corrupt';
    END IF;
    RETURN node;
END
$$;

CREATE FUNCTION {prefix}_session_write_digest_node(
    session_key TEXT, at_revision BIGINT, node_key BYTEA, node_leaf BYTEA,
    node_left BYTEA, node_right BYTEA
) RETURNS BYTEA
LANGUAGE plpgsql VOLATILE STRICT
AS $$
DECLARE
    node_hash BYTEA := {prefix}_session_node_digest(node_key, node_leaf, node_left, node_right);
BEGIN
    INSERT INTO {prefix}_session_digest_node
        (session_id, digest, component_key, leaf, left_child, right_child, created_revision)
    SELECT session_key, node_hash, node_key, node_leaf, node_left, node_right, at_revision
    WHERE NOT EXISTS (
        SELECT 1 FROM {prefix}_session_digest_node n
        WHERE n.session_id = session_key AND n.digest = node_hash
    );
    RETURN node_hash;
END
$$;

-- Immutable treap merge. A stable hash of the identity supplies deterministic
-- priorities independent of insertion order. The key breaks hash ties.
CREATE FUNCTION {prefix}_session_merge_digest_nodes(
    session_key TEXT, at_revision BIGINT, left_root BYTEA, right_root BYTEA
) RETURNS BYTEA
LANGUAGE plpgsql VOLATILE STRICT
AS $$
DECLARE
    a {prefix}_session_digest_node;
    b {prefix}_session_digest_node;
BEGIN
    IF left_root = ''::bytea THEN RETURN right_root; END IF;
    IF right_root = ''::bytea THEN RETURN left_root; END IF;
    a := {prefix}_session_read_digest_node(session_key, left_root);
    b := {prefix}_session_read_digest_node(session_key, right_root);
    IF (sha256(a.component_key), a.component_key) < (sha256(b.component_key), b.component_key)
    THEN
        RETURN {prefix}_session_write_digest_node(
            session_key, at_revision, a.component_key, a.leaf, a.left_child,
            {prefix}_session_merge_digest_nodes(session_key, at_revision, a.right_child, right_root));
    END IF;
    RETURN {prefix}_session_write_digest_node(session_key, at_revision, b.component_key, b.leaf,
        {prefix}_session_merge_digest_nodes(session_key, at_revision, left_root, b.left_child),
        b.right_child);
END
$$;

CREATE FUNCTION {prefix}_session_edit_digest(
    session_key TEXT, at_revision BIGINT, root BYTEA, changed_key BYTEA, changed_leaf BYTEA
) RETURNS BYTEA
LANGUAGE plpgsql VOLATILE STRICT
AS $$
DECLARE
    node {prefix}_session_digest_node;
    child {prefix}_session_digest_node;
    left_side BOOLEAN;
    child_root BYTEA;
    empty BYTEA := ''::bytea;
BEGIN
    IF root = empty THEN
        IF changed_leaf = empty THEN RETURN empty; END IF;
        RETURN {prefix}_session_write_digest_node(
            session_key, at_revision, changed_key, changed_leaf, empty, empty);
    END IF;
    node := {prefix}_session_read_digest_node(session_key, root);
    IF changed_key = node.component_key THEN
        IF changed_leaf = empty THEN
            RETURN {prefix}_session_merge_digest_nodes(
                session_key, at_revision, node.left_child, node.right_child);
        END IF;
        RETURN {prefix}_session_write_digest_node(
            session_key, at_revision, changed_key, changed_leaf, node.left_child, node.right_child
        );
    END IF;
    left_side := changed_key < node.component_key;
    child_root := {prefix}_session_edit_digest(session_key, at_revision,
        CASE WHEN left_side THEN node.left_child ELSE node.right_child END, changed_key, changed_leaf);
    IF child_root <> empty THEN
        child := {prefix}_session_read_digest_node(session_key, child_root);
        IF (sha256(child.component_key), child.component_key)
                < (sha256(node.component_key), node.component_key)
        THEN
            IF left_side THEN
                RETURN {prefix}_session_write_digest_node(
                    session_key, at_revision, child.component_key, child.leaf,
                    child.left_child, {prefix}_session_write_digest_node(
                        session_key, at_revision, node.component_key, node.leaf,
                        child.right_child, node.right_child));
            END IF;
            RETURN {prefix}_session_write_digest_node(
                session_key, at_revision, child.component_key, child.leaf,
                {prefix}_session_write_digest_node(
                    session_key, at_revision, node.component_key, node.leaf,
                    node.left_child, child.left_child),
                child.right_child);
        END IF;
    END IF;
    RETURN {prefix}_session_write_digest_node(session_key, at_revision, node.component_key, node.leaf,
        CASE WHEN left_side THEN child_root ELSE node.left_child END,
        CASE WHEN left_side THEN node.right_child ELSE child_root END);
END
$$;

-- Must be invoked by the root writer or the ordered backfill, on the same
-- connection as the revision and root write. This never publishes a revision.
CREATE FUNCTION {prefix}_session_pack(
    session_key TEXT, at_revision BIGINT, document TEXT,
    replaced_fields TEXT[] DEFAULT NULL, appended TEXT DEFAULT '{}'
)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE
    aggregate_document JSON := document::json;
    session_scope TEXT;
    previous_marker JSON;
    previous_revision BIGINT;
    tree_root BYTEA;
    field_scope TEXT[];
    change RECORD;
    digest TEXT;
    realization JSONB;
BEGIN
    IF json_typeof(aggregate_document) <> 'object'
        OR (
            aggregate_document->'format' IS NULL AND aggregate_document->'aggregate' IS NOT NULL
        )
        OR (
            aggregate_document->'format' IS NOT NULL AND (
                aggregate_document->>'format' IS DISTINCT FROM 'awaken.session.v2'
                OR json_typeof(aggregate_document->'aggregate') IS DISTINCT FROM 'object'
                OR EXISTS (SELECT 1 FROM json_each(aggregate_document)
                           WHERE key NOT IN ('format', 'aggregate'))
            )
        )
        OR COALESCE(aggregate_document #>> '{aggregate,session_id}', aggregate_document->>'session_id')
            IS DISTINCT FROM session_key
        OR COALESCE(aggregate_document #>> '{aggregate,revision}', aggregate_document->>'revision')
            IS DISTINCT FROM at_revision::text
    THEN
        RAISE EXCEPTION 'Session aggregate cannot be compacted; normalize legacy state first';
    END IF;

    -- Closing an interval and inserting its successor use separate commands
    -- inside this transaction so the partial unique index never sees two heads.
    IF replaced_fields IS NULL THEN
        SELECT array_agg(DISTINCT p.field) INTO field_scope
        FROM {prefix}_session_component p WHERE p.session_id = session_key AND p.until_revision IS NULL;
    ELSE
        field_scope := array_append(replaced_fields, '');
    END IF;
    WITH incoming AS MATERIALIZED (
        SELECT * FROM {prefix}_session_components(aggregate_document)
    )
    UPDATE {prefix}_session_component old
       SET until_revision = at_revision
     WHERE old.session_id = session_key AND old.until_revision IS NULL
       AND old.field = ANY(field_scope)
       AND NOT EXISTS (
           SELECT 1 FROM incoming new
           WHERE (new.kind, new.field, new.item_index, new.slot, new.value::text)
               = (old.kind, old.field, old.item_index, old.slot, old.value::text)
       );

    INSERT INTO {prefix}_session_component
        (session_id, kind, field, item_index, slot, since_revision, value)
    SELECT session_key, new.kind, new.field, new.item_index, new.slot, at_revision, new.value
    FROM (
        SELECT * FROM {prefix}_session_components(aggregate_document)
        UNION ALL
        SELECT 1::smallint, 'run_activities', (a.value->>'activity_epoch')::bigint, 0::bigint, a.value
        FROM json_array_elements(COALESCE(appended::json->'activities', '[]'::json)) a
        UNION ALL
        SELECT 1::smallint, 'closed_runtime_intervals',
               (appended::json->>'closed_offset')::bigint + i.ordinality, 0::bigint, i.value
        FROM json_array_elements(COALESCE(appended::json->'closed_intervals', '[]'::json))
             WITH ORDINALITY i
    ) new
    WHERE NOT EXISTS (
        SELECT 1 FROM {prefix}_session_component old
        WHERE old.session_id = session_key AND old.until_revision IS NULL
          AND (new.kind, new.field, new.item_index, new.slot)
            = (old.kind, old.field, old.item_index, old.slot)
    );

    SELECT scope_id INTO STRICT session_scope FROM {prefix}_session WHERE session_id = session_key;
    SELECT aggregate_json::json, revision INTO previous_marker, previous_revision
    FROM {prefix}_session_revision
    WHERE scope_id = session_scope AND session_id = session_key AND revision < at_revision
    ORDER BY revision DESC LIMIT 1;
    tree_root := COALESCE(decode(previous_marker->>'tree', 'hex'), ''::bytea);
    IF (replaced_fields IS NOT NULL AND tree_root = ''::bytea)
        OR (tree_root <> ''::bytea AND
            {prefix}_session_revision_digest(session_scope, session_key, previous_revision, tree_root)
                IS DISTINCT FROM previous_marker->>'digest')
        OR (tree_root = ''::bytea AND EXISTS (
            SELECT 1 FROM {prefix}_session_component
            WHERE session_id = session_key AND kind = 0 AND field = 'revision'
              AND item_index = 0 AND slot = 0 AND since_revision < at_revision
        ))
    THEN RAISE EXCEPTION 'Session predecessor seal is missing or invalid'; END IF;
    FOR change IN
        WITH touched AS (
            SELECT kind, field, item_index, slot
            FROM {prefix}_session_component WHERE session_id = session_key AND until_revision = at_revision
            UNION
            SELECT kind, field, item_index, slot
            FROM {prefix}_session_component WHERE session_id = session_key AND since_revision = at_revision
        ), changed AS (
            SELECT DISTINCT
                CASE WHEN field = 'event_batches' AND kind IN (1, 2, 3) THEN 1::smallint ELSE kind END AS kind,
                field, item_index,
                CASE WHEN field = 'event_batches' AND kind IN (1, 2, 3) THEN 0::bigint ELSE slot END AS slot
            FROM touched
        )
        SELECT {prefix}_session_component_key(c.kind, c.field, c.item_index, c.slot) AS key,
               COALESCE((
                   SELECT sha256(string_agg({prefix}_session_component_digest(
                       n.kind, n.field, n.item_index, n.slot, n.since_revision, n.value
                   ), ''::bytea ORDER BY n.kind, n.slot))
                   FROM {prefix}_session_component n
                   WHERE n.session_id = session_key AND n.until_revision IS NULL
                     AND n.field = c.field AND n.item_index = c.item_index
                     AND (
                         (c.field = 'event_batches' AND c.kind IN (1, 2, 3)
                          AND n.kind IN (1, 2, 3))
                         OR (n.kind, n.slot) = (c.kind, c.slot)
                     )
               ), ''::bytea) AS leaf
        FROM changed c
        WHERE (c.kind, c.field) <> (0, 'revision')
        ORDER BY key
    LOOP
        tree_root := {prefix}_session_edit_digest(session_key, at_revision, tree_root, change.key, change.leaf);
    END LOOP;
    -- Intermediate rotations and earlier edits in this write have no replay
    -- root. Older immutable nodes cannot reference nodes created at this revision.
    WITH RECURSIVE retained AS (
        SELECT n.digest, n.left_child, n.right_child
        FROM {prefix}_session_digest_node n
        WHERE n.session_id = session_key AND n.digest = tree_root AND n.created_revision = at_revision
        UNION
        SELECT child.digest, child.left_child, child.right_child
        FROM retained parent
        CROSS JOIN LATERAL unnest(ARRAY[parent.left_child, parent.right_child]) edge(digest)
        JOIN {prefix}_session_digest_node child
          ON child.session_id = session_key AND child.digest = edge.digest
         AND child.created_revision = at_revision
    )
    DELETE FROM {prefix}_session_digest_node n
    WHERE n.session_id = session_key AND n.created_revision = at_revision
      AND NOT EXISTS (SELECT 1 FROM retained WHERE retained.digest = n.digest);
    digest := {prefix}_session_revision_digest(session_scope, session_key, at_revision, tree_root);
    SELECT value::jsonb INTO realization
    FROM {prefix}_session_component
    WHERE session_id = session_key AND kind = 0 AND field = 'realization'
      AND item_index = 0 AND slot = 0 AND until_revision IS NULL;

    -- Only the root-owner SQL lookup needs a projection in the marker. Its
    -- authoritative value, like the other fields, is reassembled from facts.
    RETURN '{"format":"awaken.session.compact.v1","digest":'
        || to_json(digest)::text
        || ',"tree":' || to_json(encode(tree_root, 'hex'))::text
        || ',"aggregate":'
        || jsonb_build_object('realization', realization)::text
        || '}';
END
$$;

-- Reconstruct the exact legacy logical document. All component reads share
-- the outer statement's MVCC snapshot, including the historical revision row.
CREATE FUNCTION {prefix}_session_expand(session_key TEXT, at_revision BIGINT, document TEXT)
RETURNS TEXT
LANGUAGE plpgsql STABLE STRICT
AS $$
DECLARE
    expanded JSON;
    digest TEXT;
    realization JSONB;
    marker JSONB;
    tree_root BYTEA;
    proof_ok BOOLEAN;
BEGIN
    IF NOT {prefix}_session_is_compact(document) THEN
        RETURN document;
    END IF;

    marker := document::jsonb;
    IF marker->>'tree' IS NULL OR marker->>'tree' !~ '^[0-9a-f]{64}$' THEN
        RETURN document;
    END IF;
    tree_root := decode(marker->>'tree', 'hex');
    IF tree_root IS NULL OR octet_length(tree_root) <> 32 THEN
        RETURN document;
    END IF;
    WITH RECURSIVE nodes AS (
        SELECT n.* FROM {prefix}_session_digest_node n
        WHERE n.session_id = session_key AND n.digest = tree_root
        UNION
        SELECT child.* FROM nodes parent
        CROSS JOIN LATERAL unnest(ARRAY[parent.left_child, parent.right_child]) edge(digest)
        JOIN {prefix}_session_digest_node child
          ON child.session_id = session_key AND child.digest = edge.digest
    ), visible AS MATERIALIZED (
        SELECT kind, field, item_index, slot, since_revision, value
        FROM {prefix}_session_component
        WHERE session_id = session_key AND since_revision <= at_revision
          AND (until_revision IS NULL OR until_revision > at_revision)
    ), event_slots AS (
        SELECT item_index, slot,
               (max(value::text) FILTER (WHERE kind = 2))::json AS state,
               (max(value::text) FILTER (WHERE kind = 3))::json AS payload
        FROM visible WHERE kind IN (2, 3)
        GROUP BY item_index, slot
    ), entries AS (
        SELECT item_index,
            json_agg(
                CASE WHEN payload IS NULL THEN state
                     ELSE {prefix}_session_json_field(state, 'event', payload) END
                ORDER BY slot
            ) AS items
        FROM event_slots
        GROUP BY item_index
    ), array_rows AS (
        SELECT field, item_index,
            (max(value::text) FILTER (WHERE NOT is_events))::json AS value,
            (max(value::text) FILTER (WHERE is_events))::json AS events
        FROM (
            SELECT field, item_index, value, FALSE AS is_events FROM visible WHERE kind = 1
            UNION ALL
            SELECT 'event_batches', item_index, items, TRUE FROM entries
        ) sources
        GROUP BY field, item_index
    ), arrays AS (
        SELECT v.field, json_agg(
            CASE WHEN v.events IS NULL THEN v.value
                 ELSE {prefix}_session_json_field(v.value, 'events', v.events) END
            ORDER BY v.item_index
        ) AS items
        FROM array_rows v
        GROUP BY v.field
    )
    SELECT CASE WHEN (SELECT value::text FROM visible WHERE kind = 4) = 'null'
                THEN aggregate_state ELSE json_build_object(
                    'format', (SELECT value FROM visible WHERE kind = 4), 'aggregate', aggregate_state
                )
           END,
           {prefix}_session_revision_digest(
               (SELECT scope_id FROM {prefix}_session WHERE session_id = session_key),
               session_key, at_revision, tree_root
           ),
           (SELECT value::jsonb FROM visible
            WHERE kind = 0 AND field = 'realization' AND item_index = 0 AND slot = 0),
           (SELECT count(*) = 1 + COALESCE(sum(
               (left_child <> ''::bytea)::int + (right_child <> ''::bytea)::int
           ), 0) FROM nodes)
           AND (SELECT count(*) = 1 FROM visible
                WHERE (kind, field, item_index, slot, since_revision, value::text)
                      = (0, 'revision', 0, 0, at_revision, at_revision::text))
           AND NOT EXISTS (
               SELECT 1
               FROM nodes n FULL JOIN (
                   SELECT {prefix}_session_component_key(kind, field, item_index, slot) AS key,
                          sha256(string_agg({prefix}_session_component_digest(
                              kind, field, item_index, slot, since_revision, value
                          ), ''::bytea ORDER BY kind, slot)) AS leaf
                   FROM visible WHERE (kind, field) <> (0, 'revision')
                   GROUP BY key
               ) v ON v.key = n.component_key
               WHERE n.leaf IS DISTINCT FROM v.leaf
                  OR n.digest <> {prefix}_session_node_digest(
                      n.component_key, n.leaf, n.left_child, n.right_child
                  )
           )
    INTO expanded, digest, realization, proof_ok
    FROM (
        SELECT json_object_agg(v.field,
            CASE WHEN a.items IS NULL THEN v.value
                 WHEN {prefix}_session_component_array(v.field) = '' THEN a.items
                 ELSE {prefix}_session_json_field(
                     v.value, {prefix}_session_component_array(v.field), a.items
                 )
            END
        ) AS aggregate_state
        FROM visible v LEFT JOIN arrays a ON a.field = v.field
        WHERE v.kind = 0
    ) reconstructed;

    IF NOT proof_ok OR digest IS NULL OR digest IS DISTINCT FROM marker->>'digest'
        OR COALESCE(realization, 'null'::jsonb)
            IS DISTINCT FROM marker #> '{aggregate,realization}'
    THEN
        -- The original codec rejects this storage marker as an unsupported
        -- aggregate. Preserve its row-level quarantine and fail closed rather
        -- than aborting every other Session in a reconciliation page.
        RETURN document;
    END IF;
    RETURN expanded::text;
END
$$;

-- Return a verified component range at the supplied revision. The ordered
-- digest tree keeps out-of-range children opaque. An absent in-range child,
-- unexpected stored row, or changed value invalidates the whole selected range.
CREATE FUNCTION {prefix}_session_component_range(
    session_scope TEXT, session_key TEXT, at_revision BIGINT, document TEXT,
    component_kind SMALLINT, field_name TEXT, first_item BIGINT, last_item BIGINT
) RETURNS JSON
LANGUAGE plpgsql STABLE STRICT
AS $$
DECLARE
    marker JSON := document::json;
    lower_key BYTEA;
    upper_key BYTEA;
    tree_root BYTEA;
    proven BOOLEAN;
    items JSON;
BEGIN
    IF first_item < 0 OR first_item > last_item OR (component_kind, field_name) = (0, 'revision')
    THEN RAISE EXCEPTION 'invalid Session component range'; END IF;
    IF NOT {prefix}_session_is_compact(document) THEN
        RETURN COALESCE((
            SELECT json_agg(p.value ORDER BY p.item_index, p.slot)
            FROM {prefix}_session_components(marker) p
            WHERE p.kind = component_kind AND p.field = field_name
              AND p.item_index BETWEEN first_item AND last_item
        ), '[]'::json);
    END IF;
    tree_root := decode(marker->>'tree', 'hex');
    IF octet_length(tree_root) IS DISTINCT FROM 32
        OR {prefix}_session_revision_digest(session_scope, session_key, at_revision, tree_root)
            IS DISTINCT FROM marker->>'digest'
    THEN RAISE EXCEPTION 'Session component range root is corrupt'; END IF;

    lower_key := {prefix}_session_component_key(component_kind, field_name, first_item, 0::bigint);
    upper_key := {prefix}_session_component_key(
        component_kind, field_name, last_item, 9223372036854775807::bigint
    );
    WITH RECURSIVE path(digest) AS (
        VALUES (tree_root)
        UNION
        SELECT edge.digest
        FROM path parent
        JOIN {prefix}_session_digest_node n ON n.session_id = session_key AND n.digest = parent.digest
        CROSS JOIN LATERAL unnest(ARRAY[
            CASE WHEN lower_key < n.component_key THEN n.left_child END,
            CASE WHEN upper_key > n.component_key THEN n.right_child END
        ]) edge(digest)
        WHERE edge.digest <> ''::bytea
    ), nodes AS MATERIALIZED (
        SELECT p.digest, n.component_key, n.leaf, n.left_child, n.right_child
        FROM path p LEFT JOIN {prefix}_session_digest_node n
          ON n.session_id = session_key AND n.digest = p.digest
    ), visible AS MATERIALIZED (
        SELECT p.kind, p.item_index, p.slot, p.value,
            {prefix}_session_component_key(p.kind, p.field, p.item_index, p.slot) AS key,
            {prefix}_session_component_digest(
                p.kind, p.field, p.item_index, p.slot, p.since_revision, p.value
            ) AS leaf
        FROM {prefix}_session_component p
        WHERE p.session_id = session_key AND p.field = field_name
          AND (p.kind = component_kind
              OR (field_name = 'event_batches' AND component_kind IN (1, 2, 3) AND p.kind IN (1, 2, 3)))
          AND p.item_index BETWEEN first_item AND last_item
          AND p.since_revision <= at_revision
          AND (p.until_revision IS NULL OR p.until_revision > at_revision)
    )
    SELECT NOT EXISTS (
        SELECT 1 FROM nodes n WHERE n.digest IS DISTINCT FROM
            {prefix}_session_node_digest(n.component_key, n.leaf, n.left_child, n.right_child)
    ) AND NOT EXISTS (
        SELECT 1
        FROM (SELECT * FROM nodes WHERE component_key BETWEEN lower_key AND upper_key) n
        FULL JOIN (
            SELECT key, sha256(string_agg(leaf, ''::bytea ORDER BY kind, slot)) AS leaf
            FROM visible GROUP BY key
        ) v ON v.key = n.component_key
        WHERE n.leaf IS DISTINCT FROM v.leaf
    ), (SELECT json_agg(v.value ORDER BY v.item_index, v.slot) FROM visible v
        WHERE v.kind = component_kind)
    INTO proven, items;
    IF NOT proven THEN RAISE EXCEPTION 'Session component range is corrupt'; END IF;
    RETURN COALESCE(items, '[]'::json);
END
$$;

CREATE FUNCTION {prefix}_session_write_document(session_key TEXT, at_revision BIGINT, document TEXT)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF (SELECT compact FROM {prefix}_session_storage_format) THEN
        RETURN {prefix}_session_pack(session_key, at_revision, document);
    END IF;
    RETURN document;
END
$$;

-- Old writers are fenced at their existing revision insert; their earlier
-- root mutation, receipts and outbox all roll back with this transaction.
CREATE FUNCTION {prefix}_session_require_compact_revision() RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
BEGIN
    IF (SELECT compact FROM {prefix}_session_storage_format)
        AND NOT {prefix}_session_is_compact(NEW.aggregate_json)
    THEN
        RAISE EXCEPTION 'Session compact history requires a compatible writer';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER {prefix}_session_require_compact_revision
    BEFORE INSERT ON {prefix}_session_revision
    FOR EACH ROW EXECUTE FUNCTION {prefix}_session_require_compact_revision();

-- Operational backfill, ordered by original revision and bounded per call.
-- The same root lock serializes this with serving mutations and deletion.
CREATE FUNCTION {prefix}_session_compact_history(session_key TEXT, batch_size BIGINT)
RETURNS BIGINT
LANGUAGE plpgsql VOLATILE STRICT
AS $$
DECLARE
    prior RECORD;
    changed BIGINT := 0;
    session_scope TEXT;
    packed_through BIGINT;
BEGIN
    IF batch_size < 1 OR batch_size > 1000 THEN
        RAISE EXCEPTION 'Session compaction batch size must be between 1 and 1000';
    END IF;
    SELECT scope_id INTO session_scope
    FROM {prefix}_session WHERE session_id = session_key FOR UPDATE;
    IF NOT FOUND THEN
        RETURN 0;
    END IF;
    IF (SELECT compact FROM {prefix}_session_storage_format) THEN
        RAISE EXCEPTION 'Complete Session history backfill before switching writers';
    END IF;
    -- The revision field changes at every supported historical coordinate.
    -- Its last component is the durable keyset boundary of the backfill.
    SELECT COALESCE(MAX(since_revision), 0) INTO packed_through
    FROM {prefix}_session_component
    WHERE session_id = session_key AND kind = 0 AND field = 'revision'
      AND item_index = 0 AND slot = 0;
    FOR prior IN
        SELECT revision, aggregate_json FROM {prefix}_session_revision
        WHERE scope_id = session_scope AND session_id = session_key AND revision > packed_through
        ORDER BY revision LIMIT batch_size
    LOOP
        UPDATE {prefix}_session_revision
           SET aggregate_json = {prefix}_session_pack(session_key, prior.revision, prior.aggregate_json)
         WHERE scope_id = session_scope AND session_id = session_key AND revision = prior.revision;
        changed := changed + 1;
    END LOOP;
    RETURN changed;
END
$$;

-- Operator invokes this only after reader compatibility is deployed and
-- backfill is complete. A root lock drains mutation and backfill transactions.
CREATE FUNCTION {prefix}_session_enable_compact_storage() RETURNS VOID
LANGUAGE plpgsql VOLATILE
AS $$
BEGIN
    LOCK TABLE {prefix}_session IN EXCLUSIVE MODE;
    IF (SELECT compact FROM {prefix}_session_storage_format) THEN
        RETURN;
    END IF;
    IF (SELECT EXISTS (
        SELECT 1 FROM {prefix}_session_revision WHERE NOT {prefix}_session_is_compact(aggregate_json)
    )) THEN
        RAISE EXCEPTION 'Session history backfill is incomplete';
    END IF;
    UPDATE {prefix}_session head
       SET aggregate_json = history.aggregate_json
      FROM {prefix}_session_revision history
     WHERE history.session_id = head.session_id AND history.revision = head.revision
       AND NOT EXISTS (
           SELECT 1
           FROM {prefix}_session_components(head.aggregate_json::json) current_parts
           FULL JOIN (
               SELECT kind, field, item_index, slot, value
               FROM {prefix}_session_component
               WHERE session_id = head.session_id AND since_revision <= head.revision
                 AND (until_revision IS NULL OR until_revision > head.revision)
           ) stored_parts USING (kind, field, item_index, slot)
           WHERE current_parts.value::text IS DISTINCT FROM stored_parts.value::text
       );
    UPDATE {prefix}_session_storage_format SET compact = TRUE;
END
$$;


REVOKE EXECUTE ON FUNCTION {prefix}_session_compact_history(TEXT, BIGINT) FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION {prefix}_session_enable_compact_storage() FROM PUBLIC;
