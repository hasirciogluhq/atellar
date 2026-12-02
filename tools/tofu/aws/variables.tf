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
  clusters = sort(distinct([for n in local.workers : n.cluster]))
  # The Hub listens on 7440, the Manager of the i-th cluster on 7441 + i.
  manager_port = { for i, c in local.clusters : c => 7441 + i }
  # A NATed worker reaches the internet through the NAT serving its segment.
  nat_of  = { for k, n in local.nodes : n.segment => k if n.role == "nat" }
  e2e_dir = abspath("${path.module}/../../../.e2e/aws")
}
