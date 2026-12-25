resource "tls_private_key" "ssh" {
  algorithm = "ED25519"
}

resource "aws_key_pair" "e2e" {
  key_name   = local.name
  public_key = tls_private_key.ssh.public_key_openssh
}

resource "local_sensitive_file" "ssh_key" {
  filename        = "${local.e2e_dir}/id_ed25519"
  content         = tls_private_key.ssh.private_key_openssh
  file_permission = "0600"
}

data "aws_ami" "alpine" {
  owners      = ["538276064493"]
  most_recent = true
  filter {
    name   = "name"
    values = ["alpine-3.*-aarch64-uefi-tiny-r0"]
  }
  filter {
    name   = "architecture"
    values = ["arm64"]
  }
}

data "aws_ssm_parameter" "debian11" {
  name = "/aws/service/debian/release/11/latest/arm64"
}

locals {
  image = {
    for k, n in local.nodes : k => k == var.min_kernel_worker
    ? { id = nonsensitive(data.aws_ssm_parameter.debian11.value), user = "admin" }
    : { id = data.aws_ami.alpine.id, user = "alpine" }
  }
  # Public workers in a segment get a second interface there.
  segment_nic = { for k, n in local.workers : k => n if n.public && try(n.segment, null) != null }
}

resource "aws_network_interface" "segment" {
  for_each        = local.segment_nic
  subnet_id       = aws_subnet.segment[each.value.segment].id
  security_groups = [aws_security_group.segment[each.value.segment].id]
  tags            = { Name = "${local.name}-${each.key}-${each.value.segment}" }
}

resource "aws_instance" "node" {
  for_each      = local.nodes
  ami           = local.image[each.key].id
  instance_type = each.value.type
  key_name      = aws_key_pair.e2e.key_name
  instance_market_options {
    market_type = "spot"
    spot_options {
      spot_instance_type             = "one-time"
      instance_interruption_behavior = "terminate"
    }
  }
  subnet_id                   = each.value.public ? aws_subnet.public.id : aws_subnet.segment[each.value.segment].id
  associate_public_ip_address = each.value.public
  vpc_security_group_ids = (
    !each.value.public ? [aws_security_group.segment[each.value.segment].id] :
    each.value.role == "nat" ? [aws_security_group.public.id, aws_security_group.segment[each.value.segment].id] :
    [aws_security_group.public.id]
  )
  # A NAT forwards its segment's traffic.
  source_dest_check = each.value.role != "nat"
  root_block_device {
    volume_type = "gp3"
    volume_size = each.value.disk
  }
  metadata_options {
    http_tokens   = "required"
    http_endpoint = "enabled"
  }
  volume_tags = merge({ Name = "${local.name}-${each.key}" }, { (local.topology.tag.key) = local.topology.tag.value })
  tags        = { Name = "${local.name}-${each.key}" }
}

resource "aws_network_interface_attachment" "segment" {
  for_each             = local.segment_nic
  instance_id          = aws_instance.node[each.key].id
  network_interface_id = aws_network_interface.segment[each.key].id
  device_index         = 1
}

# SSH access for `atellar-e2e aws`: public nodes directly, NATed ones through the system VM.
resource "local_file" "ssh_config" {
  filename        = "${local.e2e_dir}/ssh_config"
  file_permission = "0600"
  content = join("\n", concat(
    [for k, n in local.nodes : "Host ${k}\n  HostName ${n.public ? aws_instance.node[k].public_ip : aws_instance.node[k].private_ip}\n  User ${local.image[k].user}\n${n.public ? "" : "  ProxyJump system\n"}"],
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
