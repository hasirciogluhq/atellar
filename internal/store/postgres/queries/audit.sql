-- name: AppendAudit :exec
INSERT INTO audit_log (time, subject, entry) VALUES ($1, $2, $3);

-- name: ListAudit :many
SELECT entry FROM audit_log
WHERE @subject::text = '' OR subject = @subject
ORDER BY seq DESC
LIMIT @max;
