use std::collections::{BTreeSet, HashMap};

use atellar_api::v1;
use ipnet::IpNet;
use sha2::{Digest, Sha256};

use crate::{Node, Reach};

/// Groups node interfaces into underlay segments. Two interfaces are linked
/// when a probe between their nodes was answered on one of them and their
/// prefixes overlap; a segment is a connected component of interfaces, so a
/// node with two NICs can be in two segments. Only components with at least
/// two nodes and one node of `cluster` are returned.
///
/// Overlapping prefixes contain one another, so the shortest prefix of a
/// component contains every member address and becomes its CIDR. The name is
/// `<cluster>-<cidr slug>`; when components share a CIDR, the one whose
/// smallest member name sorts first keeps the plain name and the others get
/// `-<smallest member name>` appended.
pub(crate) fn segments(cluster: &str, nodes: &[Node], reach: &[Reach]) -> Vec<v1::Segment> {
    let by_name: HashMap<&str, &Node> = nodes.iter().map(|n| (n.name.as_str(), n)).collect();
    let mut ifaces = Vec::new();
    let mut index = HashMap::new();
    for n in nodes {
        for prefix in &n.underlay {
            index.entry((n.name.as_str(), *prefix)).or_insert_with(|| {
                ifaces.push((n, *prefix));
                ifaces.len() - 1
            });
        }
    }

    let mut parent: Vec<usize> = (0..ifaces.len()).collect();
    for r in reach {
        let (Some(from), Some(to)) = (by_name.get(r.from.as_str()), by_name.get(r.to.as_str())) else { continue };
        for tp in to.underlay.iter().filter(|p| p.addr() == r.addr) {
            for fp in from.underlay.iter().filter(|p| overlaps(p, tp)) {
                let from = root(&mut parent, index[&(r.from.as_str(), *fp)]);
                let to = root(&mut parent, index[&(r.to.as_str(), *tp)]);
                parent[from] = to;
            }
        }
    }

    let mut groups: HashMap<usize, Vec<(&Node, IpNet)>> = HashMap::new();
    for (i, iface) in ifaces.iter().enumerate() {
        groups.entry(root(&mut parent, i)).or_default().push(*iface);
    }
    let mut components: Vec<(IpNet, BTreeSet<&str>)> = groups
        .into_values()
        .filter(|group| group.iter().any(|(n, _)| n.cluster == cluster))
        .filter_map(|group| {
            let cidr = group.iter().map(|(_, prefix)| prefix).min_by_key(|p| p.prefix_len())?.trunc();
            Some((cidr, group.iter().map(|(n, _)| n.name.as_str()).collect::<BTreeSet<_>>()))
        })
        .filter(|(_, members)| members.len() > 1)
        .collect();
    components.sort_unstable();

    let mut previous = None;
    let mut out: Vec<v1::Segment> = components
        .into_iter()
        .map(|(cidr, members)| {
            let nodes: Vec<String> = members.into_iter().map(str::to_owned).collect();
            let mut name = format!("{cluster}-{}", cidr.to_string().replace(['.', ':', '/'], "-"));
            if previous.replace(cidr) == Some(cidr) {
                name = format!("{name}-{}", nodes[0]);
            }
            v1::Segment {
                meta: v1::Meta { name: label(name), ..Default::default() }.into(),
                cluster: cluster.to_owned(),
                cidr: cidr.to_string(),
                nodes,
                ..Default::default()
            }
        })
        .collect();
    out.sort_by(|x, y| x.meta.name.cmp(&y.meta.name));
    out
}

/// The representative of `i`'s component; shortens the way there.
fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

pub(crate) fn overlaps(a: &IpNet, b: &IpNet) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

/// Keeps a generated name a valid DNS label: longer names are cut and made
/// unique with a hash.
pub(crate) fn label(name: String) -> String {
    if name.len() <= 63 {
        return name;
    }
    let hash = hex::encode(&Sha256::digest(&name)[..4]);
    format!("{}-{hash}", &name[..name.floor_char_boundary(54)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{aws_nodes, aws_reach, reach};

    fn lan(name: &str, cluster: &str, prefix: &str) -> Node {
        Node {
            name: name.to_owned(),
            cluster: cluster.to_owned(),
            underlay: vec![prefix.parse().unwrap()],
            ..Default::default()
        }
    }

    #[test]
    fn finds_segments() {
        let long = "n".repeat(60);
        let longer = format!("{long}x");
        let shortened = label(format!("c1-10-0-0-0-24-{long}"));
        let two_nics = Node {
            underlay: vec!["10.0.0.1/24".parse().unwrap(), "10.1.0.1/24".parse().unwrap()],
            ..lan("m", "c1", "::/0")
        };
        for (name, cluster, nodes, reach, want) in [
            (
                "aws topology, cross-cluster segments, node without underlay",
                "c1",
                aws_nodes(),
                aws_reach(),
                vec![
                    "c1-10-0-1-0-24 10.0.1.0/24 c1-w1,c2-w2,c3-w1".to_owned(),
                    "c1-10-0-2-0-24 10.0.2.0/24 c1-w2,c2-w1".to_owned(),
                ],
            ),
            (
                "aws topology seen by c3 skips segments without a c3 node",
                "c3",
                aws_nodes(),
                aws_reach(),
                vec!["c3-10-0-1-0-24 10.0.1.0/24 c1-w1,c2-w2,c3-w1".to_owned()],
            ),
            (
                "two components with the same cidr",
                "c1",
                vec![
                    lan("b1", "c1", "10.0.0.1/24"),
                    lan("b2", "c1", "10.0.0.2/24"),
                    lan("a1", "c1", "10.0.0.1/24"),
                    lan("a2", "c1", "10.0.0.2/24"),
                ],
                vec![reach("b2", "b1", "10.0.0.1"), reach("a1", "a2", "10.0.0.2")],
                vec!["c1-10-0-0-0-24 10.0.0.0/24 a1,a2".to_owned(), "c1-10-0-0-0-24-b1 10.0.0.0/24 b1,b2".to_owned()],
            ),
            (
                "collision name longer than a DNS label is shortened",
                "c1",
                vec![
                    lan("a1", "c1", "10.0.0.1/24"),
                    lan("a2", "c1", "10.0.0.2/24"),
                    lan(&long, "c1", "10.0.0.1/24"),
                    lan(&longer, "c1", "10.0.0.2/24"),
                ],
                vec![reach("a1", "a2", "10.0.0.2"), reach(&long, &longer, "10.0.0.2")],
                vec!["c1-10-0-0-0-24 10.0.0.0/24 a1,a2".to_owned(), format!("{shortened} 10.0.0.0/24 {long},{longer}")],
            ),
            (
                "transitive membership and the shortest prefix as cidr",
                "c1",
                vec![lan("a", "c1", "10.0.0.5/16"), lan("b", "c1", "10.0.1.6/24"), lan("c", "c2", "10.0.2.7/24")],
                vec![reach("a", "b", "10.0.1.6"), reach("c", "a", "10.0.0.5")],
                vec!["c1-10-0-0-0-16 10.0.0.0/16 a,b,c".to_owned()],
            ),
            (
                "a node with two interfaces is in two segments",
                "c1",
                vec![two_nics, lan("a", "c1", "10.0.0.2/24"), lan("b", "c1", "10.1.0.2/24")],
                vec![reach("m", "a", "10.0.0.2"), reach("m", "b", "10.1.0.2")],
                vec!["c1-10-0-0-0-24 10.0.0.0/24 a,m".to_owned(), "c1-10-1-0-0-24 10.1.0.0/24 b,m".to_owned()],
            ),
            (
                "ipv6",
                "c1",
                vec![lan("a", "c1", "fd00:1::5/64"), lan("b", "c1", "fd00:1::6/64")],
                vec![reach("a", "b", "fd00:1::6")],
                vec!["c1-fd00-1---64 fd00:1::/64 a,b".to_owned()],
            ),
            (
                "overlap without a probe is no segment",
                "c1",
                vec![lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.0.0.2/24")],
                vec![],
                vec![],
            ),
            (
                "probe without overlapping prefixes is no segment",
                "c1",
                vec![lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.9.0.2/24")],
                vec![reach("a", "b", "10.9.0.2")],
                vec![],
            ),
            (
                "probe answered on an address the node does not have",
                "c1",
                vec![lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.0.0.2/24")],
                vec![reach("a", "b", "10.0.0.9")],
                vec![],
            ),
            (
                "probe of an unknown node",
                "c1",
                vec![lan("a", "c1", "10.0.0.1/24")],
                vec![reach("a", "gone", "10.0.0.9")],
                vec![],
            ),
        ] {
            let got = segments(cluster, &nodes, &reach);
            assert!(got.iter().all(|s| s.cluster == cluster && !s.trusted && s.meta.name.len() <= 63), "{name}");
            let got: Vec<_> = got.iter().map(|s| format!("{} {} {}", s.meta.name, s.cidr, s.nodes.join(","))).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn labels() {
        for name in ["c1-w1--c1-w2".to_owned(), "a".repeat(63)] {
            assert_eq!(label(name.clone()), name);
        }
        // Computed by the Go implementation.
        assert_eq!(label("a".repeat(64)), format!("{}-ffe054fe", "a".repeat(54)));
        assert_ne!(label("a".repeat(64)), label("a".repeat(65)));
    }
}
