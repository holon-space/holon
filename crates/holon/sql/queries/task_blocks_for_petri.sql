-- `Block::try_from` REQUIRES every edge column plus the typed scalar columns
-- (`marks`/`collapsed`/`widget_only`/`block_type`) — a read that omits one fails the whole
-- row rather than yielding a block with a silently empty edge set. The `block`
-- matview hydrates all four junction aggregates, so project them verbatim.
--
-- Two reads, because `id IN (SELECT ...)` as one more OR arm keeps the engine
-- from finding the required blocks by their id. The second read leaves out what
-- the first one gives.
SELECT
    id, parent_id, content, content_type, source_language,
    source_name, properties, marks, collapsed, widget_only, block_type,
    created_at, updated_at,
    tags, requires, advice_suppressed, contributes_to
FROM (
    SELECT
        id, parent_id, content, content_type, source_language,
        source_name, properties, marks, collapsed, widget_only, block_type,
        created_at, updated_at,
        tags, requires, advice_suppressed, contributes_to, sort_key
    FROM block
    WHERE json_extract(properties, '$.task_state') IS NOT NULL
       OR json_extract(properties, '$.prototype_for') IS NOT NULL
       OR json_extract(properties, '$.verb_op') IS NOT NULL
       OR json_extract(properties, '$.is_self') = true
    UNION ALL
    SELECT
        id, parent_id, content, content_type, source_language,
        source_name, properties, marks, collapsed, widget_only, block_type,
        created_at, updated_at,
        tags, requires, advice_suppressed, contributes_to, sort_key
    FROM block
    WHERE id IN (SELECT required_id FROM block_requires)
      AND json_extract(properties, '$.task_state') IS NULL
      AND json_extract(properties, '$.prototype_for') IS NULL
      AND json_extract(properties, '$.verb_op') IS NULL
      AND (json_extract(properties, '$.is_self') = true) IS NOT true
)
ORDER BY parent_id, sort_key
