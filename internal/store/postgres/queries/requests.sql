-- name: InsertRequestID :execrows
INSERT INTO request_ids (tbl, request_id, object) VALUES ($1, $2, $3)
ON CONFLICT DO NOTHING;

-- name: GetRequestID :one
SELECT object FROM request_ids WHERE tbl = $1 AND request_id = $2;
