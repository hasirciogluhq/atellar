// The e2e topology, shared with the OpenTofu config (tools/tofu/aws) through tools/topology.json.
// local.ts builds it as Docker containers, lima.ts as Lima VMs; topology.test.ts checks its rules.
// tools/ts/README.md explains the layout and how segments and NAT are modeled.
import topology from "../topology.json";

export type Segment = keyof typeof topology.segments;

export interface Node {
  name: string;
  role: "system" | "nat" | "worker";
  type: string; // AWS instance type
  disk: number; // GiB
  public: boolean; // has a public IP on the public network
  cluster?: string;
  segment?: Segment; // worker: has an interface in this segment; nat: serves this segment
  relay?: boolean; // label atellar.io/relay=true
  ingress?: boolean; // label atellar.io/ingress=true
}

// A worker without a public IP lives only in its segment and reaches the internet through the
// NAT that serves that segment. Each NATed worker has its own NAT (own public IP), so two NATed
// peers never share a NAT and hairpinning cannot shortcut hole punching or relaying.
export const NODES = topology.nodes as Node[];
export const SEGMENTS = topology.segments;

export const natFor = (n: Node) => NODES.find((x) => x.role === "nat" && x.segment === n.segment);
