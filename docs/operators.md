# Your own kinds and operators

Teach Atellar a new kind of object, then use it like a built-in one:

```bash
atellar kinds create postgres --field version=string --field replicas=int:1 --template postgres.yaml
atellar create postgres mydb -n shop --set version=17
atellar list postgres
```

`mydb` now has a running Deployment, a Service and a Secret with a generated password. Nothing was
programmed: the template says what belongs to every `postgres`.

## Kinds and objects

A field is a `string`, an `int` or a `bool`. With a default (`replicas=int:1`) it is optional, without
one it is required. The Hub refuses objects that do not fit.

```bash
atellar update postgres mydb -n shop --set replicas=2     # --unset replicas: back to the default
atellar get postgres mydb -n shop
atellar watch postgres
atellar delete postgres mydb -n shop                      # and everything it owns
atellar kinds update postgres --field tls=bool:false --template postgres.yaml   # or --remove-field
atellar kinds delete postgres                             # only without objects
```

## Templates

[`postgres.yaml`](../crates/operator/examples/postgres.yaml), a YAML or JSON list of resources with the
field names of the [API](../api/atellar/v1):

```yaml
- secret:
    data: { password: "{{ random.password }}" }
- deployment:
    replicas: "{{ replicas }}"
    template:
      labels: { postgres: "{{ name }}" }
      spec:
        image: "postgres:{{ version }}"
        env:
          - { name: POSTGRES_PASSWORD, secret: { name: "{{ name }}", key: password } }
        readiness_probe: { tcp: { port: 5432 } }
- service:
    selector: { postgres: "{{ name }}" }
    ports: [{ port: 5432 }]
```

- `{{ version }}` is a field, `{{ name }}` and `{{ namespace }}` are those of the object. Quote values
  that start with `{{`.
- `{{ random.password }}` is a generated value that stays the same for the life of the object. Any name
  works, but only in a `secret`; other resources refer to that Secret.
- Possible resources: containers, Deployments, DaemonSets, Jobs, CronJobs, Services, Ingresses,
  NetworkPolicies, AccessGrants, Configs and Secrets. Whoever creates or changes an object whose
  template has an AccessGrant needs `access_grants:write` in its namespace. Each resource gets the name of the object unless `meta.name` says
  otherwise (needed for a second one of the same type).
- The Hub creates, changes and removes the resources as soon as the object or the template changes, and
  undoes what somebody else changes or deletes. The object is ready when its Deployments are.

There are no conditions and loops. When a template is not enough, write an operator.

## Operators in Rust

One function that brings an object to life, here the whole program
([`redis.rs`](../crates/operator/examples/redis.rs)):

```rust
use atellar_operator::{Context, Labels, Object, Result, Status, ready, v1, waiting};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Redis {
    version: String,
    replicas: i32,
}

pub async fn reconcile(ctx: Context, redis: Object<Redis>) -> Result<Status> {
    let Redis { version, replicas } = redis.spec;
    let labels: Labels = [("redis".into(), redis.meta.name)].into_iter().collect();
    let spec = v1::ContainerSpec { image: format!("redis:{version}"), ..Default::default() };
    let template = v1::Template { labels: labels.clone(), spec: spec.into(), ..Default::default() };
    let redis = v1::Deployment { replicas, template: template.into(), ..Default::default() };
    let status = ctx.apply(redis).await?.status;
    let ports = vec![v1::ServicePort { port: 6379, ..Default::default() }];
    ctx.apply(v1::Service { selector: labels, ports, ..Default::default() }).await?;
    if status.ready_replicas < replicas {
        return Ok(waiting(format!("{} of {replicas} replicas are ready", status.ready_replicas)));
    }
    Ok(ready())
}

#[tokio::main]
async fn main() -> Result<()> {
    atellar_operator::run("redis", reconcile).await
}
```

```bash
atellar kinds create redis --field version=string:8 --field replicas=int:1
atellar roles create redis-operator --scope objects/redis:write --scope deployments:write --scope services:write
atellar deployments create redis-operator -n shop --image ghcr.io/acme/redis-operator:1 --role redis-operator
```

- The function is called when the object or something it owns changed, and every 5 minutes. Calls for one
  object never overlap; up to 16 objects are worked on at the same time.
- `ctx.apply` creates a resource or changes it where it differs, and makes it belong to the object: it is
  deleted with the object. For anything else in the API there is `ctx.hub`.
- An error becomes the message in the status, and the function is called again after 0.5 seconds, then
  after longer pauses of up to a minute.
- An operator that also manages things outside of Atellar gets no call for a deleted object, so it has to
  look for leftovers itself.

An operator works in its own namespace. To try one on your machine, set `ATELLAR_HUB`, `ATELLAR_CA` (the
PEM text) and `ATELLAR_TOKEN` (an API key).

## Identity of containers

`--role` gives the containers of any workload, not only of operators, access to the Hub API with the scopes
of that role in their own namespace. There is no key to create or store: a credential that is
valid for 2 hours is written into the container and renewed every hour.

| In the container | |
|------------------|---|
| `ATELLAR_HUB`, `ATELLAR_CA` | address of the Hub and its CA certificate (PEM text) |
| `ATELLAR_TOKEN_FILE` | file with the current token; read it again at least once an hour |
| `ATELLAR_NAMESPACE` | namespace of the container |

- You can only name a role whose scopes you have in that namespace yourself. The same holds for the author of
  a template and, for the roles in it, for whoever creates an object.
- The credential ends with its workload, and follows changes of the role at once.
- The containers must be able to reach the Hub: the namespace needs egress to the internet or to its address.
