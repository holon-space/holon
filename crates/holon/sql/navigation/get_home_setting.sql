-- The `:home:` property of every root-layout child that sets one; Go Home
-- needs exactly one.
SELECT json_extract(properties, '$.home') AS home
FROM block
WHERE parent_id = $root_id AND json_extract(properties, '$.home') IS NOT NULL
