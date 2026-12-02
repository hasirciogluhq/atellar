# The AWS e2e topology (tools/topology.json) as OpenTofu: network, spot instances, their setup,
# and the Atellar deployment on them. State lives in .e2e/aws (gitignored); `tofu destroy`
# removes everything. Every resource carries the tag Project=atellar-e2e (provider default_tags).
terraform {
  required_version = ">= 1.8"
  required_providers {
    aws    = { source = "hashicorp/aws", version = "~> 6.0" }
    tls    = { source = "hashicorp/tls", version = "~> 4.0" }
    local  = { source = "hashicorp/local", version = "~> 2.5" }
    http   = { source = "hashicorp/http", version = "~> 3.4" }
    random = { source = "hashicorp/random", version = "~> 3.6" }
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
