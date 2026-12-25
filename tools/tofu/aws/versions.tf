# The AWS resources of the e2e topology (tools/topology.json) as OpenTofu: network and spot
# instances. `atellar-e2e aws` sets the nodes up and deploys Atellar on them over SSH. State lives
# in .e2e/aws (gitignored); `tofu destroy` removes everything. Every resource carries the tag
# Project=atellar-e2e (provider default_tags).
terraform {
  required_version = ">= 1.8"
  required_providers {
    aws   = { source = "hashicorp/aws", version = "~> 6.0" }
    tls   = { source = "hashicorp/tls", version = "~> 4.0" }
    local = { source = "hashicorp/local", version = "~> 2.5" }
  }
  backend "local" {
    path = "../../../.e2e/aws/tofu.tfstate"
  }
}

provider "aws" {
  region = local.topology.region
  default_tags {
    tags = { (local.topology.tag.key) = local.topology.tag.value }
  }
}
