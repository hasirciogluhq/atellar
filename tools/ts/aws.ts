// Access to the AWS e2e topology that OpenTofu (tools/tofu/aws) built and manages: commands on the
// nodes over SSH, the operator CLI, NAT modes. Nothing here creates or deletes AWS resources.
import { $ } from "bun";
import { resolve } from "node:path";

const DIR = resolve(import.meta.dir, "../../.e2e/aws");
const TOFU = resolve(import.meta.dir, "../tofu/aws");
const nodes: Record<string, { public_ip: string | null }> = JSON.parse(await $`tofu -chdir=${TOFU} output -json nodes`.quiet().text());

const quote = (s: string) => `'${s.replaceAll("'", `'\\''`)}'`;

export async function exec(node: string, cmd: string) {
  const p = Bun.spawn(["ssh", "-F", `${DIR}/ssh_config`, node, `sudo sh -c ${quote(cmd)}`], { stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  return { code, out: out.trim(), err: err.trim() };
}

export async function cli(...args: string[]) {
  const p = Bun.spawn([`${DIR}/atellar`, ...args], { env: { ...process.env, ATELLAR_CONFIG: `${DIR}/config.json` }, stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  if (code) throw new Error(`atellar ${args.join(" ")}: ${err || out}`);
  return out;
}

// nat runs the NAT instance's atellar-nat script (tools/tofu/aws/scripts/node.sh.tftpl).
export async function nat(name: string, mode: "cone" | "symmetric") {
  const r = await exec(name, `atellar-nat ${mode}`);
  if (r.code) throw new Error(`${name}: ${r.err}`);
}

export const nodeIP = (name: string) => nodes[name].public_ip!;
