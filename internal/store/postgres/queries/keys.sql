-- name: SetKey :exec
INSERT INTO keys (key, value, expire_time)
VALUES (@key, @value, CASE WHEN @ttl::float8 > 0 THEN now() + make_interval(secs => @ttl::float8) END)
ON CONFLICT (key) DO UPDATE SET value = excluded.value, expire_time = excluded.expire_time;

-- name: PruneKeys :exec
DELETE FROM keys WHERE expire_time <= now();

-- name: ListKeys :many
SELECT key, value FROM keys
WHERE starts_with(key, @prefix) AND (expire_time IS NULL OR expire_time > now());

-- name: DeleteKey :exec
DELETE FROM keys WHERE key = $1;
