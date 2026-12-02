output "zone" {
  value = local.zone
}

output "hub" {
  value = "${local.system_ip}:7440"
}

# What the test suite needs about each node (scripts/ts reads `tofu output -json nodes`).
output "nodes" {
  value = {
    for k, n in local.nodes : k => merge(n, {
      public_ip  = n.public ? aws_eip.node[k].public_ip : null
      private_ip = aws_network_interface.primary[k].private_ip
      segment_ip = contains(keys(local.segment_nic), k) ? aws_network_interface.segment[k].private_ip : null
      nat        = n.role == "worker" && !n.public ? local.nat_of[n.segment] : null
    })
  }
}

# Spot prices of the chosen zone, public IPv4 ($0.005/h each) and gp3 ($0.08/GB-month).
output "hourly_usd" {
  value = (
    sum([for n in local.nodes : tonumber(data.aws_ec2_spot_price.price["${local.zone}/${n.type}"].spot_price)])
    + 0.005 * length(aws_eip.node)
    + 0.08 / 730 * sum([for n in local.nodes : n.disk])
  )
}
