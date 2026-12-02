-- Kind tables: the common columns, the typed columns of store.Kind.Columns
-- (enum columns hold store.EnumName values) and data, the protojson of the
-- whole object and the only column reads decode.

CREATE SEQUENCE resource_version;

CREATE TYPE network_type AS ENUM ('unspecified', 'default', 'private');
CREATE TYPE node_state AS ENUM ('unspecified', 'ready', 'not_ready', 'lost');
CREATE TYPE container_phase AS ENUM ('unspecified', 'pending', 'creating', 'running', 'backoff', 'succeeded', 'failed');
CREATE TYPE job_phase AS ENUM ('unspecified', 'running', 'succeeded', 'failed');
CREATE TYPE service_mode AS ENUM ('unspecified', 'vip', 'dns');
CREATE TYPE ingress_protocol AS ENUM ('unspecified', 'http', 'tcp');
CREATE TYPE subject_type AS ENUM ('unspecified', 'user', 'automation', 'manager', 'node', 'workload');
CREATE TYPE join_token_kind AS ENUM ('unspecified', 'node', 'manager');

CREATE TABLE namespaces (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    network_type network_type NOT NULL,
    namespace_id bigint NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON namespaces USING gin (labels);
CREATE INDEX ON namespaces (network_type);
CREATE INDEX ON namespaces (namespace_id);

CREATE TABLE clusters (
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
CREATE INDEX ON clusters USING gin (labels);

CREATE TABLE nodes (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    state node_state NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON nodes USING gin (labels);
CREATE INDEX ON nodes (cluster);
CREATE INDEX ON nodes (state);

CREATE TABLE containers (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    node text NOT NULL,
    owner text NOT NULL,
    phase container_phase NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON containers USING gin (labels);
CREATE INDEX ON containers (cluster);
CREATE INDEX ON containers (node);
CREATE INDEX ON containers (owner);
CREATE INDEX ON containers (phase);

CREATE TABLE deployments (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON deployments USING gin (labels);
CREATE INDEX ON deployments (cluster);

CREATE TABLE daemon_sets (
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
CREATE INDEX ON daemon_sets USING gin (labels);

CREATE TABLE jobs (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    owner text NOT NULL,
    phase job_phase NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON jobs USING gin (labels);
CREATE INDEX ON jobs (cluster);
CREATE INDEX ON jobs (owner);
CREATE INDEX ON jobs (phase);

CREATE TABLE cron_jobs (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON cron_jobs USING gin (labels);
CREATE INDEX ON cron_jobs (cluster);

CREATE TABLE services (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    mode service_mode NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON services USING gin (labels);
CREATE INDEX ON services (mode);

CREATE TABLE ingresses (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    protocol ingress_protocol NOT NULL,
    host text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON ingresses USING gin (labels);
CREATE INDEX ON ingresses (protocol);
CREATE INDEX ON ingresses (host);

CREATE TABLE network_policies (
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
CREATE INDEX ON network_policies USING gin (labels);

CREATE TABLE configs (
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
CREATE INDEX ON configs USING gin (labels);

CREATE TABLE secrets (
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
CREATE INDEX ON secrets USING gin (labels);

CREATE TABLE users (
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
CREATE INDEX ON users USING gin (labels);

CREATE TABLE api_keys (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    subject_type subject_type NOT NULL,
    subject text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON api_keys USING gin (labels);
CREATE INDEX ON api_keys (subject_type);
CREATE INDEX ON api_keys (subject);

CREATE TABLE roles (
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
CREATE INDEX ON roles USING gin (labels);

CREATE TABLE role_bindings (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    subject_type subject_type NOT NULL,
    subject text NOT NULL,
    role text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON role_bindings USING gin (labels);
CREATE INDEX ON role_bindings (subject_type);
CREATE INDEX ON role_bindings (subject);
CREATE INDEX ON role_bindings (role);

CREATE TABLE join_tokens (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    kind join_token_kind NOT NULL,
    cluster text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON join_tokens USING gin (labels);
CREATE INDEX ON join_tokens (kind);
CREATE INDEX ON join_tokens (cluster);

CREATE TABLE ip_blocks (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    namespace_id bigint NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON ip_blocks USING gin (labels);
CREATE INDEX ON ip_blocks (cluster);
CREATE INDEX ON ip_blocks (namespace_id);

CREATE TABLE events (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    object text NOT NULL,
    cluster text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON events USING gin (labels);
CREATE INDEX ON events (object);
CREATE INDEX ON events (cluster);

CREATE TABLE segments (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    cluster text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON segments USING gin (labels);
CREATE INDEX ON segments (cluster);

CREATE TABLE paths (
    id text PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL DEFAULT '',
    name text COLLATE "C" NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}',
    annotations jsonb NOT NULL DEFAULT '{}',
    resource_version bigint NOT NULL,
    create_time timestamptz NOT NULL,
    update_time timestamptz NOT NULL,
    node_a text NOT NULL,
    node_b text NOT NULL,
    data jsonb NOT NULL,
    UNIQUE (namespace, name)
);
CREATE INDEX ON paths USING gin (labels);
CREATE INDEX ON paths (node_a);
CREATE INDEX ON paths (node_b);

-- Create request IDs per table with the object they created.
CREATE TABLE request_ids (
    tbl text NOT NULL,
    request_id text NOT NULL,
    object jsonb NOT NULL,
    PRIMARY KEY (tbl, request_id)
);

CREATE TABLE counters (
    name text PRIMARY KEY,
    value bigint NOT NULL
);

-- expire_time NULL: no expiry.
CREATE TABLE keys (
    key text COLLATE "C" PRIMARY KEY,
    value bytea NOT NULL,
    expire_time timestamptz
);
CREATE INDEX ON keys (expire_time);

CREATE TABLE leases (
    name text PRIMARY KEY,
    holder text NOT NULL,
    expire_time timestamptz NOT NULL
);

CREATE TABLE audit_log (
    seq bigserial PRIMARY KEY,
    time timestamptz NOT NULL,
    subject text NOT NULL,
    entry jsonb NOT NULL
);
CREATE INDEX ON audit_log (subject, seq);

CREATE TABLE flows (
    seq bigserial PRIMARY KEY,
    end_time timestamptz NOT NULL,
    namespace text NOT NULL,
    container text NOT NULL,
    node text NOT NULL,
    flow jsonb NOT NULL
);
CREATE INDEX ON flows (end_time);
CREATE INDEX ON flows (namespace, seq);
CREATE INDEX ON flows (container, seq);
CREATE INDEX ON flows (node, seq);

-- Event payloads too large for NOTIFY; listeners fetch them by id.
CREATE TABLE notifications (
    id bigserial PRIMARY KEY,
    create_time timestamptz NOT NULL DEFAULT now(),
    payload jsonb NOT NULL
);
