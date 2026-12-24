use atellar_api::v1::{self, NetworkType, RestartPolicy};
use atellar_auth::{BUILTIN_ROLES, SYSTEM_NAMESPACE};
use atellar_store::{Object, Result};
use v1::__buffa::oneof::{env_var, mount};

use crate::Hub;

/// Holds the CA of the ACME server for the ingress.
const ACME_CA_CONFIG: &str = "acme-ca";
const ACME_CA_PATH: &str = "/etc/atellar/acme-ca.pem";
const BPF_PATH: &str = "/sys/fs/bpf";

impl Hub {
    /// Creates the built-in roles, the system namespace and the system
    /// DaemonSets, and brings existing ones back to their built-in form.
    pub(crate) async fn seed(&self) -> Result<()> {
        for (name, scopes) in BUILTIN_ROLES {
            self.ensure(v1::Role {
                meta: v1::Meta { name: (*name).into(), ..Default::default() }.into(),
                scopes: scopes.iter().map(|s| (*s).into()).collect(),
                builtin: true,
                ..Default::default()
            })
            .await?;
        }
        if self.table::<v1::Namespace>().find("", SYSTEM_NAMESPACE).await?.is_none() {
            self.create_missing(v1::Namespace {
                meta: v1::Meta { name: SYSTEM_NAMESPACE.into(), ..Default::default() }.into(),
                network_type: NetworkType::Default.into(),
                namespace_id: self.next_namespace_id().await?,
                internet_egress: true,
                ..Default::default()
            })
            .await?;
        }
        if !self.config.acme_ca.is_empty() {
            let ca = String::from_utf8_lossy(&self.config.acme_ca).into_owned();
            self.ensure(v1::Config {
                meta: system_meta(ACME_CA_CONFIG).into(),
                data: [("ca.pem".to_owned(), ca)].into_iter().collect(),
                ..Default::default()
            })
            .await?;
        }
        for daemon_set in self.system_daemon_sets() {
            self.ensure_with(daemon_set, |new, stored: &v1::DaemonSet| new.status.clone_from(&stored.status)).await?;
        }
        Ok(())
    }

    /// Creates an object or resets the stored one to it, except for its
    /// identity and times.
    pub(crate) async fn ensure<T: Object>(&self, object: T) -> Result<()> {
        self.ensure_with(object, |_, _| {}).await
    }

    /// Like [`Hub::ensure`]; `keep` takes over more of the stored object.
    async fn ensure_with<T: Object>(&self, object: T, keep: fn(&mut T, &T)) -> Result<()> {
        let exists = self.change(object.meta(), |stored: &mut T| {
            let mut new = object.clone();
            *new.meta_mut() = v1::Meta { labels: object.meta().labels.clone(), ..stored.meta().clone() };
            keep(&mut new, stored);
            let changed = new != *stored;
            *stored = new;
            changed
        });
        if exists.await? { Ok(()) } else { self.create_missing(object).await }
    }

    /// The next namespace ID; IDs are unique and never reused.
    pub(crate) async fn next_namespace_id(&self) -> Result<u32> {
        Ok(self.store.next("namespace_id").await? as u32)
    }

    fn system_daemon_sets(&self) -> [v1::DaemonSet; 2] {
        let config = &self.config;
        let daemon_set = |role: &str, env, mounts| {
            let labels: buffa::Map<_, _> = [("atellar.io/system".to_owned(), role.to_owned())].into_iter().collect();
            let spec = v1::ContainerSpec {
                image: config.system_image.clone(),
                command: ["atellar", role, "run"].map(Into::into).into(),
                env,
                mounts,
                resources: v1::Resources {
                    cpu_request_millis: 50,
                    memory_request_bytes: 32 << 20,
                    ..Default::default()
                }
                .into(),
                restart_policy: RestartPolicy::Always.into(),
                host_network: true,
                privileged: true,
                ..Default::default()
            };
            v1::DaemonSet {
                meta: v1::Meta { labels: labels.clone(), ..system_meta(role) }.into(),
                template: v1::Template { labels, spec: spec.into(), ..Default::default() }.into(),
                ..Default::default()
            }
        };

        let mount = |path: &str, source: mount::Source, read_only| v1::Mount {
            path: path.into(),
            source: Some(source),
            read_only,
            ..Default::default()
        };
        let dns = daemon_set("dns", vec![], vec![mount(BPF_PATH, mount::Source::HostPath(BPF_PATH.into()), true)]);

        let mut env = Vec::new();
        let mut mounts = Vec::new();
        let mut set = |name: &str, value: &str| {
            if !value.is_empty() {
                let source = Some(env_var::Source::Value(value.into()));
                env.push(v1::EnvVar { name: name.into(), source, ..Default::default() });
            }
        };
        if !config.acme_ca.is_empty() {
            set("ATELLAR_ACME_CA", ACME_CA_PATH);
            let key = v1::KeyRef { name: ACME_CA_CONFIG.into(), key: "ca.pem".into(), ..Default::default() };
            mounts.push(mount(ACME_CA_PATH, mount::Source::Config(key.into()), false));
        }
        set("ATELLAR_ACME_DIRECTORY", &config.acme_directory);
        set("ATELLAR_ACME_EMAIL", &config.acme_email);
        let mut ingress = daemon_set("ingress", env, mounts);
        ingress.placement = v1::Placement {
            node_selector: [("atellar.io/ingress".to_owned(), "true".to_owned())].into_iter().collect(),
            ..Default::default()
        }
        .into();
        [dns, ingress]
    }
}

fn system_meta(name: &str) -> v1::Meta {
    v1::Meta { name: name.into(), namespace: SYSTEM_NAMESPACE.into(), ..Default::default() }
}
