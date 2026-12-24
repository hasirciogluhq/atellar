use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use atellar_api::v1;
use atellar_api::v1::__buffa::oneof::resource::Kind;

/// An index of the Manager's namespaces and DNS records. It never changes; new
/// records make a new one.
#[derive(Default)]
pub struct Records {
    /// By lowercase name.
    namespaces: HashMap<String, Namespace>,
    /// Whether the namespace with an ID is Default.
    default: HashMap<u32, bool>,
    /// By namespace ID and lowercase name.
    names: HashMap<u32, HashMap<String, Addresses>>,
}

struct Namespace {
    id: u32,
    default: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Addresses {
    pub ipv4: Vec<Ipv4Addr>,
    pub ipv6: Vec<Ipv6Addr>,
}

/// A name that exists without addresses.
static NO_ADDRESSES: Addresses = Addresses { ipv4: Vec::new(), ipv6: Vec::new() };

impl Records {
    pub fn new<'a>(items: impl Iterator<Item = &'a v1::Resource>) -> Self {
        let mut records = Self::default();
        for item in items {
            match &item.kind {
                Some(Kind::Namespace(ns)) => {
                    let default = ns.network_type == v1::NetworkType::Default;
                    records.namespaces.insert(ns.meta.name.to_lowercase(), Namespace { id: ns.namespace_id, default });
                    records.default.insert(ns.namespace_id, default);
                }
                Some(Kind::DnsRecord(r)) => {
                    records.names.entry(r.namespace_id).or_default().insert(r.name.to_lowercase(), Addresses::new(r));
                }
                _ => {}
            }
        }
        records
    }

    /// Resolves lowercase labels relative to the cluster domain for a container
    /// of namespace `asker`: `<name>` in the asker's namespace,
    /// `<name>.<namespace>` in its own or, between Default namespaces, another
    /// namespace. `None` is NXDOMAIN. The domain itself and namespaces exist
    /// without addresses, so resolvers that cut at NXDOMAIN (RFC 8020) still
    /// find the names below them.
    pub fn lookup(&self, asker: u32, labels: &[&str]) -> Option<&Addresses> {
        match labels {
            [] => Some(&NO_ADDRESSES),
            [name] => {
                self.addresses(asker, name).or_else(|| self.visible(asker, name).is_some().then_some(&NO_ADDRESSES))
            }
            [name, namespace] => self.addresses(self.visible(asker, namespace)?, name),
            _ => None,
        }
    }

    fn addresses(&self, namespace: u32, name: &str) -> Option<&Addresses> {
        self.names.get(&namespace)?.get(name)
    }

    /// The ID of the namespace called `name` if the asker may resolve names in
    /// it: its own namespace, or any Default namespace when the asker's is
    /// Default too. Private namespaces never see each other.
    fn visible(&self, asker: u32, name: &str) -> Option<u32> {
        let (target, own_default) = (self.namespaces.get(name)?, *self.default.get(&asker)?);
        (target.id == asker || (own_default && target.default)).then_some(target.id)
    }
}

impl Addresses {
    /// Skips empty addresses (a container without an address yet).
    fn new(record: &v1::DNSRecord) -> Self {
        Self {
            ipv4: record.ipv4.iter().filter_map(|a| a.parse().ok()).collect(),
            ipv6: record.ipv6.iter().filter_map(|a| a.parse().ok()).collect(),
        }
    }
}
