// The AWS e2e topology. OpenTofu (tools/tofu/aws) owns the AWS resources; this file sets the
// nodes up over SSH and hands them to deploy.ts, which deploys Atellar on them and gives the
// checks access. Nothing here creates or deletes AWS resources. README.md describes the commands.
import topology from "../topology.json";
import { REPO, deployment, run, sh, until } from "./deploy";
import { NODES, type Node } from "./topology";

// What OpenTofu knows about the nodes, read on first use: build needs no topology.
let nodes: Record<string, { public_ip: string | null }> | undefined;
function publicIP(name: string) {
  nodes ??= JSON.parse(Bun.spawnSync(["tofu", `-chdir=${REPO}/tools/tofu/aws`, "output", "-json", "nodes"]).stdout.toString());
  return nodes![name].public_ip!;
}

const d = deployment("aws", publicIP, () => `${publicIP("system")}:7440`);
export const { exec, cli, nat, nodeIP } = d;

// setup installs what each node needs (aws/install.sh) and readies it for its role. The system
// VM and the NATs go first: NATed workers are reached through the one and reach the internet
// through the others.
async function setup() {
  const one = async (n: Node) => {
    await until(`ssh to ${n.name}`, async () => (await sh(["ssh", "-F", `${REPO}/.e2e/aws/ssh_config`, n.name, "true"], { check: false })).code === 0);
    await d.script(n.name, "aws/install.sh", n.role, n.name, n.role === "worker" && n.public && n.segment ? "2" : "1");
    await d.prepare(n, topology.vpc_cidr);
    console.log(`${n.name}: set up`);
  };
  await Promise.all(NODES.filter((n) => n.role !== "worker").map(one));
  await Promise.all(NODES.filter((n) => n.role === "worker").map(one));
}

// A deployment is setup (once per topology), build, ship, control-plane, join.
if (import.meta.main) await run("aws.ts", { setup, ...d.steps });
