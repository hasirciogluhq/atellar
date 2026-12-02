// AWS e2e topology: pure data, read by aws.ts and checked by topology.test.ts.
// README.md explains the layout and how segments and NAT are modeled.

export const REGION = "eu-north-1";
export const TAG = { Key: "Project", Value: "atellar-e2e" };

export const VPC_CIDR = "10.90.0.0/16";
export const PUBLIC_SUBNET = "10.90.0.0/24";
export const SEGMENTS = { "seg-a": "10.90.1.0/24", "seg-b": "10.90.2.0/24" } as const;
export type Segment = keyof typeof SEGMENTS;

// 0.0.0.0/0 minus 10.0.0.0/8. Public-facing security group rules use these instead of 0.0.0.0/0,
// so a node's private address in the public subnet is unreachable from inside the VPC and the
// "public network" behaves like the internet: reachable only through public IPs.
export const PUBLIC_CIDRS = [
  "0.0.0.0/5",
  "8.0.0.0/7",
  "11.0.0.0/8",
  "12.0.0.0/6",
  "16.0.0.0/4",
  "32.0.0.0/3",
  "64.0.0.0/2",
  "128.0.0.0/1",
];

// Ports open on public IPs (besides SSH from the operator and ICMP).
export const PUBLIC_PORTS = [
  { proto: "udp", from: 51820, to: 51999 }, // WireGuard (51820) and relay pair ports
  { proto: "udp", from: 7474, to: 7474 }, // probes: the Manager tells public nodes from NATed ones
  { proto: "tcp", from: 80, to: 80 }, // ingress
  { proto: "tcp", from: 443, to: 443 }, // ingress
  { proto: "tcp", from: 7440, to: 7449 }, // Hub (7440) and one Manager per cluster (7441+) on the system VM
];

export interface Node {
  name: string;
  role: "system" | "nat" | "worker";
  type: string;
  disk: number; // GiB
  public: boolean; // gets an Elastic IP on its primary interface in the public subnet
  cluster?: string;
  segment?: Segment; // worker: has an interface in this segment; nat: serves this segment
  relay?: boolean; // label atellar.io/relay=true
}

// A worker without a public IP lives only in its segment and reaches the internet through the
// NAT that serves that segment. Each NATed worker has its own NAT (own public IP), so two NATed
// peers never share a NAT and hairpinning cannot shortcut hole punching or relaying.
export const NODES: Node[] = [
  { name: "system", role: "system", type: "t4g.small", disk: 8, public: true },
  { name: "nat-a", role: "nat", type: "t4g.nano", disk: 4, public: true, segment: "seg-a" },
  { name: "nat-b", role: "nat", type: "t4g.nano", disk: 4, public: true, segment: "seg-b" },
  { name: "c1-w1", role: "worker", type: "t4g.micro", disk: 6, public: true, cluster: "c1", segment: "seg-a", relay: true },
  { name: "c1-w2", role: "worker", type: "t4g.micro", disk: 6, public: false, cluster: "c1", segment: "seg-b" },
  { name: "c2-w1", role: "worker", type: "t4g.micro", disk: 6, public: true, cluster: "c2", segment: "seg-b", relay: true },
  { name: "c2-w2", role: "worker", type: "t4g.micro", disk: 6, public: false, cluster: "c2", segment: "seg-a" },
  { name: "c3-w1", role: "worker", type: "t4g.micro", disk: 6, public: true, cluster: "c3", segment: "seg-a", relay: true },
  { name: "c3-w2", role: "worker", type: "t4g.micro", disk: 6, public: true, cluster: "c3" },
];

export const natFor = (n: Node) => NODES.find((x) => x.role === "nat" && x.segment === n.segment);
