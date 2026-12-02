-- name: NextCounter :one
INSERT INTO counters (name, value) VALUES ($1, 1)
ON CONFLICT (name) DO UPDATE SET value = counters.value + 1
RETURNING value;

-- name: NextResourceVersion :one
SELECT nextval('resource_version')::bigint;
