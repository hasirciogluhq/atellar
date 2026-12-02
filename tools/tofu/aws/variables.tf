variable "min_kernel_worker" {
  description = "Worker that runs Debian 11 (kernel 5.10, the plan's minimum) instead of Alpine; empty for none."
  type        = string
  default     = ""
}

locals {
  topology = jsondecode(file("${path.module}/../../topology.json"))
  name     = local.topology.tag.value
  nodes    = { for n in local.topology.nodes : n.name => n }
  workers  = { for k, n in local.nodes : k => n if n.role == "worker" }
  # A NATed worker reaches the internet through the NAT serving its segment.
  nat_of  = { for k, n in local.nodes : n.segment => k if n.role == "nat" }
  e2e_dir = abspath("${path.module}/../../../.e2e/aws")
}
