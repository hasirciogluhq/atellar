CREATE TABLE kinds (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON kinds USING gin (labels);

CREATE TABLE objects (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    kind text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON objects USING gin (labels);
CREATE INDEX ON objects (kind);
