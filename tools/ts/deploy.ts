// Deploys Atellar from the working tree on an e2e topology whose nodes are reached over SSH (the
// AWS instances of aws.ts, the Lima VMs of lima.ts), one step per command, and gives the checks
// access to the nodes. The topology's files live in .e2e/<name>/; its owner writes ssh_config
// there, with one host per node name.
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { NODES, type Node } from "./topology";

export const REPO = resolve(import.meta.dir, "../..");
const WORKERS = NODES.filter((n) => n.role === "worker");
const CLUSTERS = [...new Set(WORKERS.map((n) => n.cluster!))];
const SYSTEM = NODES.find((n) => n.role === "system")!;

const quote = (s: string) => `'${s.replaceAll("'", `'\\''`)}'`;

export async function sh(cmd: string[], opts: { stdin?: Blob; env?: Record<string, string>; check?: boolean } = {}) {
  const p = Bun.spawn(cmd, { cwd: REPO, env: { ...process.env, ...opts.env }, stdin: opts.stdin ?? "ignore", stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  if (code && opts.check !== false) throw new Error(`${cmd.slice(0, 4).join(" ")}: exit ${code}\n${out}${err}`);
  return { code, out: out.trim(), err: err.trim() };
}

export async function until(what: string, ok: () => Promise<boolean>, minutes = 5) {
  for (const end = Date.now() + minutes * 60_000; Date.now() < end; await Bun.sleep(3000)) if (await ok()) return;
  throw new Error(`timed out waiting for ${what}`);
}

// deployment is the topology called name. nodeIP is a node's public address; hub is where this
// machine reaches the Hub.
export function deployment(name: string, nodeIP: (node: string) => string, hub: () => string) {
  const DIR = `${REPO}/.e2e/${name}`;
  const CLI = `${DIR}/atellar`;
  const IMAGE = `atellar:${name}`;
  const TAR = `${DIR}/image.tar.gz`;
  const STATE = `${DIR}/deploy.json`;
  const SSH = ["-F", `${DIR}/ssh_config`];
  mkdirSync(DIR, { recursive: true });

  // exec runs a shell command as root on a node.
  const exec = (node: string, cmd: string) => sh(["ssh", ...SSH, node, `sudo sh -c ${quote(cmd)}`], { check: false });

  // script runs a shell script of this directory as root on a node and returns its output. A
  // bare Alpine has only doas; Lima's Alpine has both, but lets the login user use only sudo.
  const script = async (node: string, file: string, ...args: string[]) =>
    (await sh(["ssh", ...SSH, node, `$(command -v sudo || echo doas) sh -s -- ${args.map(quote).join(" ")}`], { stdin: Bun.file(`${import.meta.dir}/${file}`) })).out;

  async function must(node: string, cmd: string) {
    const r = await exec(node, cmd);
    if (r.code) throw new Error(`${node}: ${r.out}${r.err}`);
  }

  const cli = async (...args: string[]) => (await sh([CLI, ...args], { env: { ATELLAR_CONFIG: `${DIR}/config.json` } })).out;

  // The admin token and secret key (made once) and the Hub's CA hash, kept between the steps.
  function state(): { admin: string; secretKey: string; caHash?: string } {
    if (!existsSync(STATE)) save({ admin: randomBytes(24).toString("hex"), secretKey: randomBytes(32).toString("base64") });
    return JSON.parse(readFileSync(STATE, "utf8"));
  }
  const save = (s: object) => writeFileSync(STATE, JSON.stringify(s), { mode: 0o600 });

  // prepare readies a node for its role (deploy/node.sh). inside is the range a NAT serves.
  const prepare = (n: Node, inside: string) => script(n.name, "deploy/node.sh", n.role, inside);

  // build makes the operator CLI and the arm64 image from the working tree.
  async function build() {
    const version = `e2e-${Date.now()}`;
    await Promise.all([
      sh(["go", "build", "-o", CLI, "./cmd/atellar"]),
      sh(["docker", "build", "-q", "--platform", "linux/arm64", "--build-arg", `VERSION=${version}`, "-t", IMAGE, "."]),
    ]);
    await sh(["sh", "-c", `docker save ${IMAGE} | gzip > ${TAR}`]);
    console.log(`built ${version}`);
  }

  // ship installs the build on the system VM and the workers. Only the image is uploaded, once:
  // the system VM takes the node binary out of it and serves both to the workers (port 8099)
  // while they install. The image goes into containerd directly, so no registry is needed.
  async function ship() {
    await sh(["scp", ...SSH, TAR, `${SYSTEM.name}:/tmp/image.tar.gz`]);
    await must(SYSTEM.name, [
      "rm -rf /tmp/ship && mkdir /tmp/ship && gunzip -c /tmp/image.tar.gz > /tmp/ship/image.tar && rm /tmp/image.tar.gz",
      `docker load -q -i /tmp/ship/image.tar && id=$(docker create ${IMAGE}) && docker cp $id:/usr/local/bin/atellar /tmp/ship/atellar && docker rm $id`,
      "install -m 755 /tmp/ship/atellar /usr/local/bin/atellar",
      "docker rm -f atl-ship 2>/dev/null; docker run -d --name atl-ship --network host -v /tmp/ship:/www:ro busybox:1.37 httpd -f -p 8099 -h /www",
    ].join(" && "));
    const from = `http://${nodeIP(SYSTEM.name)}:8099`;
    await Promise.all(WORKERS.map((n) => must(n.name, [
      `curl -fsS -o /tmp/atellar ${from}/atellar && install -m 755 /tmp/atellar /usr/local/bin/atellar && rm /tmp/atellar`,
      `curl -fsS ${from}/image.tar | ctr -n atellar images import -`,
    ].join(" && "))));
    await must(SYSTEM.name, "docker rm -f atl-ship && rm -rf /tmp/ship");
    console.log("shipped");
  }

  // controlPlane (re)starts Postgres, Pebble, the Hub and the Managers on the system VM
  // (deploy/control-plane.sh) with empty state and logs this machine's CLI in.
  async function controlPlane() {
    const s = state();
    s.caHash = (await script(SYSTEM.name, "deploy/control-plane.sh", IMAGE, s.admin, s.secretKey, nodeIP(SYSTEM.name), ...CLUSTERS)).split("\n").pop()!;
    save(s);
    await cli("login", "--hub", hub(), "--token", s.admin, "--ca-cert-hash", s.caHash, "--name", name);
    console.log(`control plane up: hub ${hub()}`);
  }

  // join admits every worker into its cluster and waits until all are ready.
  async function join() {
    const { caHash } = state();
    const ip = nodeIP(SYSTEM.name);
    await Promise.all(WORKERS.map(async (n) => {
      const token = (await cli("join-tokens", "create", "--cluster", n.cluster!)).match(/--token (\S+)/)![1];
      const labels = [n.relay && "atellar.io/relay=true", n.ingress && "atellar.io/ingress=true"].filter(Boolean).map((l) => ` --label ${l}`).join("");
      await must(n.name, [
        `grep -q ' pebble$' /etc/hosts || echo '${ip} pebble' >> /etc/hosts`,
        `atellar agent join --manager ${ip}:${7441 + CLUSTERS.indexOf(n.cluster!)} --token ${token} --ca-cert-hash ${caHash} --name ${n.name}${labels}`,
        "atellar agent install",
      ].join(" && "));
    }));
    await until("all nodes ready", async () => (await cli("nodes", "list")).split("\n").filter((l) => l.includes(" ready ")).length === WORKERS.length);
    console.log(await cli("nodes", "list"));
  }

  // nat runs a NAT's atellar-nat script (deploy/node.sh).
  async function nat(node: string, mode: "cone" | "symmetric") {
    const r = await exec(node, `atellar-nat ${mode}`);
    if (r.code) throw new Error(`${node}: ${r.err}`);
  }

  return { exec, script, cli, nat, nodeIP, prepare, steps: { build, ship, "control-plane": controlPlane, join } };
}

// run is the command line of a topology file: one step per command.
export async function run(file: string, steps: Record<string, () => Promise<void>>) {
  const step = steps[Bun.argv[2]];
  if (step) await step();
  else console.log(`usage: bun tools/ts/${file} ${Object.keys(steps).join("|")}`);
}
