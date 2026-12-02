-- name: Notify :exec
-- The channel is the schema, so stores in different schemas of one database
-- do not receive each other's events.
SELECT pg_notify(current_schema(), @payload::text);

-- name: PruneNotifications :exec
DELETE FROM notifications WHERE create_time < now() - interval '5 minutes';

-- name: InsertNotification :one
INSERT INTO notifications (payload) VALUES ($1) RETURNING id;

-- name: GetNotification :one
SELECT payload FROM notifications WHERE id = $1;
