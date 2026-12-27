-- Reads block_raw and not `block`: a change of a list there can compute every line
-- below again, though no list is a column here.
WITH RECURSIVE paths AS (
    -- Base case: root blocks (those whose parent is the no-parent sentinel, not another block)
    SELECT
        id,
        parent_id,
        sort_key,
        content,
        content_type,
        source_language,
        source_name,
        properties,
        property_kinds,
        collapsed,
        widget_only,
        created_at,
        updated_at,
        write_seq,
        '/' || id as path,
        id as root_id
    FROM block_raw
    WHERE parent_id LIKE 'sentinel:%'
      AND id != 'sentinel:no_parent'

    UNION ALL

    -- Recursive case: build path from parent
    SELECT
        b.id,
        b.parent_id,
        b.sort_key,
        b.content,
        b.content_type,
        b.source_language,
        b.source_name,
        b.properties,
        b.property_kinds,
        b.collapsed,
        b.widget_only,
        b.created_at,
        b.updated_at,
        b.write_seq,
        p.path || '/' || b.id as path,
        p.root_id
    FROM block_raw b
    INNER JOIN paths p ON b.parent_id = p.id
)
SELECT * FROM paths
