# Atellar on the nodes: build from the working tree, copy the binary and the system image to the
# system VM and the workers, run Postgres, Pebble, the Hub and one Manager per cluster in Docker
# on the system VM, and join every worker into its cluster as an OpenRC (or systemd) service.

resource "random_password" "admin" {
  length  = 32
  special = false
}

# The Hub's secret encryption key: 32 bytes, base64.
resource "random_id" "secret_key" {
  byte_length = 32
}

locals {
  repo = abspath("${path.module}/../../..")
  # Rebuild when the Go sources or the image definition change.
  source_hash = sha1(join("", [
    for f in sort(setunion(fileset(local.repo, "{api,client,cmd,internal}/**"), ["go.mod", "go.sum", "Dockerfile"])) :
    filesha1("${local.repo}/${f}")
  ]))
  docker_image = "atellar:aws"
  system_ip    = aws_eip.node["system"].public_ip
  # SSH to a node: public nodes directly, NATed ones through the system VM.
  connection = {
    for k, n in local.nodes : k => {
      host    = n.public ? aws_eip.node[k].public_ip : aws_network_interface.primary[k].private_ip
      user    = local.image[k].user
      bastion = n.public ? null : local.system_ip
    }
  }
  ssh = "ssh -F ${local.e2e_dir}/ssh_config"
}

resource "local_file" "ssh_config" {
  filename        = "${local.e2e_dir}/ssh_config"
  file_permission = "0600"
  content = join("\n", concat(
    [for k, c in local.connection : "Host ${k}\n  HostName ${c.host}\n  User ${c.user}\n${c.bastion == null ? "" : "  ProxyJump system\n"}"],
    [<<-EOT
    Host *
      IdentityFile ${local_sensitive_file.ssh_key.filename}
      StrictHostKeyChecking no
      UserKnownHostsFile /dev/null
      LogLevel ERROR
      ConnectTimeout 10
      ServerAliveInterval 30
    EOT
    ]
  ))
}

# The operator CLI for this machine, the arm64 node binary and the system image.
resource "terraform_data" "build" {
  triggers_replace = [local.source_hash]
  provisioner "local-exec" {
    working_dir = local.repo
    command     = <<-EOT
      set -eu
      v=e2e-${substr(local.source_hash, 0, 12)}
      go build -o ${local.e2e_dir}/atellar ./cmd/atellar
      GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go build -trimpath \
        -ldflags "-s -w -X github.com/hasirciogluhq/atellar/internal/version.Version=$v" \
        -o ${local.e2e_dir}/atellar-linux-arm64 ./cmd/atellar
      docker build -q --platform linux/arm64 --build-arg VERSION=$v -t ${local.docker_image} .
      docker save -o ${local.e2e_dir}/image.tar ${local.docker_image}
    EOT
  }
}

# Waits for the boot-time setup, then installs the binary and imports the image (containerd's
# atellar namespace on workers, so no registry is needed; Docker on the system VM).
resource "terraform_data" "ship" {
  for_each         = { for k, n in local.nodes : k => n if n.role != "nat" }
  triggers_replace = [terraform_data.build.id, aws_instance.node[each.key].id]
  connection {
    type         = "ssh"
    host         = local.connection[each.key].host
    user         = local.connection[each.key].user
    private_key  = tls_private_key.ssh.private_key_openssh
    bastion_host = local.connection[each.key].bastion
    bastion_user = local.image["system"].user
    timeout      = "15m"
  }
  provisioner "remote-exec" {
    inline = ["until [ -f /run/atellar-ready ] || [ -f /run/atellar-failed ]; do sleep 5; done; [ -f /run/atellar-ready ]"]
  }
  provisioner "file" {
    source      = "${local.e2e_dir}/atellar-linux-arm64"
    destination = "/tmp/atellar"
  }
  provisioner "file" {
    source      = "${local.e2e_dir}/image.tar"
    destination = "/tmp/image.tar"
  }
  provisioner "remote-exec" {
    inline = [
      "sudo install -m 755 /tmp/atellar /usr/local/bin/atellar",
      each.value.role == "system" ? "sudo docker load -q -i /tmp/image.tar" : "sudo ctr -n atellar images import /tmp/image.tar",
      "rm -f /tmp/atellar /tmp/image.tar",
    ]
  }
}

resource "terraform_data" "control_plane" {
  triggers_replace = [terraform_data.ship["system"].id]
  connection {
    type        = "ssh"
    host        = local.system_ip
    user        = local.image["system"].user
    private_key = tls_private_key.ssh.private_key_openssh
  }
  provisioner "remote-exec" {
    inline = [templatefile("${path.module}/scripts/control-plane.sh.tftpl", {
      image      = local.docker_image
      admin      = random_password.admin.result
      secret_key = random_id.secret_key.b64_std
      system_ip  = local.system_ip
      clusters   = local.manager_port
    })]
  }
}

# Joins a worker: a join token from the Hub (CLI on the system VM), then `agent join` and
# `agent install` on the worker.
resource "terraform_data" "join" {
  for_each         = local.workers
  triggers_replace = [terraform_data.control_plane.id, terraform_data.ship[each.key].id]
  depends_on       = [local_file.ssh_config]
  provisioner "local-exec" {
    command = <<-EOT
      set -eu
      cli() { ${local.ssh} system "sudo ATELLAR_CONFIG=/etc/atellar/cli.json atellar $*"; }
      hash=$(${local.ssh} system cat /etc/atellar/ca-hash)
      token=$(cli join-tokens create --cluster ${each.value.cluster} | sed -n 's/.*--token \([^ ]*\).*/\1/p')
      ${local.ssh} ${each.key} "sudo atellar agent join --manager ${local.system_ip}:${local.manager_port[each.value.cluster]} \
        --token $token --ca-cert-hash $hash --name ${each.key}${try(each.value.relay, false) ? " --label atellar.io/relay=true" : ""}${try(each.value.ingress, false) ? " --label atellar.io/ingress=true" : ""} \
        && sudo atellar agent install"
    EOT
  }
}

# Logs this machine's CLI in (.e2e/aws/config.json) and waits until every worker is ready.
resource "terraform_data" "ready" {
  triggers_replace = [for j in terraform_data.join : j.id]
  provisioner "local-exec" {
    environment = { ATELLAR_CONFIG = "${local.e2e_dir}/config.json" }
    command     = <<-EOT
      set -eu
      cli=${local.e2e_dir}/atellar
      $cli login --hub ${local.system_ip}:7440 --token ${random_password.admin.result} \
        --ca-cert-hash $(${local.ssh} system cat /etc/atellar/ca-hash) --name aws
      for i in $(seq 120); do
        ready=$($cli nodes list | grep -c ' ready ' || true)
        [ "$ready" -eq ${length(local.workers)} ] && { $cli nodes list; exit 0; }
        sleep 5
      done
      $cli nodes list; echo "workers not ready" >&2; exit 1
    EOT
  }
}
