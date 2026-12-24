use anyhow::{Context, Result, bail};
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;
use crate::spec::{self, Labels, parse, parse_enum};

kind!(NetworkPolicy: namespaced "network-policies", Verb, network_policies {
    list_network_policies, watch_network_policies, get get_network_policy,
    delete delete_network_policy
}, |p| {
    "NAMESPACE": p.meta.namespace,
    "NAME": p.meta.name,
    "SELECTOR": selector(&p.selector),
    "INGRESS": rules(p.restrict_ingress, &p.ingress),
    "EGRESS": rules(p.restrict_egress, &p.egress),
    "AGE": age(&p.meta),
});

fn selector(labels: &Labels) -> String {
    let mut pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    pairs.join(",")
}

fn rules(restricted: bool, rules: &[v1::PolicyRule]) -> String {
    if restricted { format!("{} rules", rules.len()) } else { "open".into() }
}

#[derive(Subcommand)]
pub enum Verb {
    /// Restrict traffic of containers in a Default namespace
    #[command(long_about = "Restrict traffic of the containers matching --selector. Each --allow-from
or --allow-to is one rule: comma-separated items of namespace:k=v (peer
namespaces by label), label:k=v (peer containers), cidr:PREFIX, and
port:tcp/80 or port:udp/53. A rule without peers allows every peer; one
without ports allows every port. Giving a rule restricts that direction.")]
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// containers the policy applies to, k=v (empty: all in the namespace)
        #[arg(long, value_parser = spec::labels)]
        selector: Vec<Labels>,
        /// ingress rule (repeatable)
        #[arg(long, value_parser = parse_rule)]
        allow_from: Vec<v1::PolicyRule>,
        /// egress rule (repeatable)
        #[arg(long, value_parser = parse_rule)]
        allow_to: Vec<v1::PolicyRule>,
        /// restrict ingress even without rules (deny all)
        #[arg(long)]
        deny_ingress: bool,
        /// restrict egress even without rules (deny all)
        #[arg(long)]
        deny_egress: bool,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, selector, allow_from, allow_to, deny_ingress, deny_egress } = self;
        let policy = v1::NetworkPolicy {
            meta: ns.meta(name).into(),
            selector: spec::merge(selector),
            restrict_ingress: deny_ingress || !allow_from.is_empty(),
            restrict_egress: deny_egress || !allow_to.is_empty(),
            ingress: allow_from,
            egress: allow_to,
            ..Default::default()
        };
        let req = v1::CreateNetworkPolicyRequest { network_policy: policy.into(), ..Default::default() };
        let created = env.hub().await?.network_policies.create_network_policy(req).await?;
        env.print(&[created.into_owned()])
    }
}

/// Reads namespace:k=v,label:k=v,cidr:P,port:tcp/80 items.
fn parse_rule(s: &str) -> Result<v1::PolicyRule> {
    let mut rule = v1::PolicyRule::default();
    let mut peer = v1::PolicyPeer::default();
    for item in s.split(',') {
        match item.split_once(':').unwrap_or((item, "")) {
            ("namespace", kv) => peer.namespace_selector.extend([spec::label(kv)?]),
            ("label", kv) => peer.selector.extend([spec::label(kv)?]),
            ("cidr", cidr) => rule.peers.push(v1::PolicyPeer { cidr: cidr.into(), ..Default::default() }),
            ("port", arg) => {
                let (protocol, port) =
                    arg.split_once('/').with_context(|| format!("port {arg:?}: want tcp/PORT or udp/PORT"))?;
                rule.ports.push(v1::PolicyPort {
                    protocol: parse_enum::<v1::Protocol>(protocol)?.into(),
                    port: parse(port)?,
                    ..Default::default()
                });
            }
            _ => bail!("rule item {item:?}: want namespace:, label:, cidr: or port:"),
        }
    }
    if peer != v1::PolicyPeer::default() {
        rule.peers.push(peer);
    }
    Ok(rule)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_from_flags() {
        let peer = |ns: &[(&str, &str)], labels: &[(&str, &str)], cidr: &str| {
            let map = |kvs: &[(&str, &str)]| kvs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            v1::PolicyPeer {
                namespace_selector: map(ns),
                selector: map(labels),
                cidr: cidr.into(),
                ..Default::default()
            }
        };
        let port =
            |protocol: v1::Protocol, port| v1::PolicyPort { protocol: protocol.into(), port, ..Default::default() };
        for (input, peers, ports) in [
            (
                "namespace:team=a,label:app=api,port:tcp/80",
                vec![peer(&[("team", "a")], &[("app", "api")], "")],
                vec![port(v1::Protocol::Tcp, 80)],
            ),
            ("cidr:10.0.0.0/8,label:a=b", vec![peer(&[], &[], "10.0.0.0/8"), peer(&[], &[("a", "b")], "")], vec![]),
            ("port:udp/53", vec![], vec![port(v1::Protocol::Udp, 53)]),
        ] {
            let rule = parse_rule(input).unwrap();
            assert_eq!((rule.peers, rule.ports), (peers, ports), "{input}");
        }
        for input in ["", "label:app", "port:80", "port:icmp/1", "port:tcp/x", "ip:1.1.1.1"] {
            assert!(parse_rule(input).is_err(), "{input}");
        }
    }
}
