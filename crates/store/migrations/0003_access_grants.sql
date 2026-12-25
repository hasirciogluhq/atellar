CREATE TABLE access_grants (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    from_namespace text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON access_grants USING gin (labels);
CREATE INDEX ON access_grants (from_namespace);
