-- name: PruneFlows :exec
DELETE FROM flows WHERE end_time < now() - interval '1 hour';

-- name: InsertFlows :copyfrom
INSERT INTO flows (end_time, namespace, container, node, flow) VALUES ($1, $2, $3, $4, $5);

-- name: ListFlows :many
SELECT flow FROM flows
WHERE (@namespace::text = '' OR namespace = @namespace)
  AND (@container::text = '' OR container = @container)
  AND (@node::text = '' OR node = @node)
ORDER BY seq DESC
LIMIT @max;
