-- name: AcquireLease :one
-- Returns no row when another holder's lease is still valid.
INSERT INTO leases (name, holder, expire_time)
VALUES (@name, @holder, now() + make_interval(secs => @ttl::float8))
ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, expire_time = excluded.expire_time
WHERE leases.holder = excluded.holder OR leases.expire_time <= now()
RETURNING holder;

-- name: LeaseHolder :one
SELECT holder FROM leases WHERE name = $1;
