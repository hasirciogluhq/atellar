# Segments are isolated with security groups (all subnets of a VPC route to each other): a segment
# group admits only its own members, and the public group admits only sources outside 10.0.0.0/8,
# i.e. traffic that came through a public IP. tools/ts/README.md explains the model.

data "aws_availability_zones" "all" {
  state = "available"
}

data "aws_ec2_spot_price" "price" {
  for_each = {
    for p in setproduct(data.aws_availability_zones.all.names, distinct([for n in local.nodes : n.type])) :
    "${p[0]}/${p[1]}" => { az = p[0], type = p[1] }
  }
  instance_type     = each.value.type
  availability_zone = each.value.az
  filter {
    name   = "product-description"
    values = ["Linux/UNIX"]
  }
}

locals {
  # The zone where the whole topology costs least right now.
  zone_cost = {
    for az in data.aws_availability_zones.all.names :
    az => sum([for n in local.nodes : tonumber(data.aws_ec2_spot_price.price["${az}/${n.type}"].spot_price)])
  }
  zone = [for az, c in local.zone_cost : az if c == min(values(local.zone_cost)...)][0]
}

data "http" "operator_ip" {
  url = "https://checkip.amazonaws.com"
}

resource "aws_vpc" "e2e" {
  cidr_block = local.topology.vpc_cidr
  tags       = { Name = "${local.name}-vpc" }
}

resource "aws_internet_gateway" "e2e" {
  vpc_id = aws_vpc.e2e.id
  tags   = { Name = "${local.name}-igw" }
}

resource "aws_subnet" "public" {
  vpc_id            = aws_vpc.e2e.id
  cidr_block        = local.topology.public_subnet
  availability_zone = local.zone
  tags              = { Name = "${local.name}-public" }
}

resource "aws_subnet" "segment" {
  for_each          = local.topology.segments
  vpc_id            = aws_vpc.e2e.id
  cidr_block        = each.value
  availability_zone = local.zone
  tags              = { Name = "${local.name}-${each.key}" }
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.e2e.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.e2e.id
  }
  tags = { Name = "${local.name}-public" }
}

resource "aws_route_table_association" "public" {
  subnet_id      = aws_subnet.public.id
  route_table_id = aws_route_table.public.id
}

# Each segment reaches the internet through its NAT instance.
resource "aws_route_table" "segment" {
  for_each = local.topology.segments
  vpc_id   = aws_vpc.e2e.id
  route {
    cidr_block           = "0.0.0.0/0"
    network_interface_id = aws_network_interface.primary[local.nat_of[each.key]].id
  }
  tags = { Name = "${local.name}-${each.key}" }
}

resource "aws_route_table_association" "segment" {
  for_each       = local.topology.segments
  subnet_id      = aws_subnet.segment[each.key].id
  route_table_id = aws_route_table.segment[each.key].id
}

resource "aws_security_group" "public" {
  name        = "${local.name}-public"
  description = "atellar e2e public network"
  vpc_id      = aws_vpc.e2e.id
  ingress {
    protocol    = "tcp"
    from_port   = 22
    to_port     = 22
    cidr_blocks = ["${chomp(data.http.operator_ip.response_body)}/32"]
  }
  ingress {
    protocol    = "icmp"
    from_port   = -1
    to_port     = -1
    cidr_blocks = local.topology.public_cidrs
  }
  dynamic "ingress" {
    for_each = local.topology.public_ports
    content {
      protocol    = ingress.value.proto
      from_port   = ingress.value.from
      to_port     = ingress.value.to
      cidr_blocks = local.topology.public_cidrs
    }
  }
  egress {
    protocol    = "-1"
    from_port   = 0
    to_port     = 0
    cidr_blocks = ["0.0.0.0/0"]
  }
  tags = { Name = "${local.name}-public" }
}

resource "aws_security_group" "segment" {
  for_each    = local.topology.segments
  name        = "${local.name}-${each.key}"
  description = "atellar e2e ${each.key}"
  vpc_id      = aws_vpc.e2e.id
  ingress {
    protocol  = "-1"
    from_port = 0
    to_port   = 0
    self      = true
  }
  # SSH to NATed workers jumps through the system VM.
  ingress {
    protocol    = "tcp"
    from_port   = 22
    to_port     = 22
    cidr_blocks = [local.topology.vpc_cidr]
  }
  # Whatever a NAT forwards from the internet: the NAT instance alone decides NAT behavior.
  ingress {
    protocol    = "udp"
    from_port   = 0
    to_port     = 65535
    cidr_blocks = local.topology.public_cidrs
  }
  egress {
    protocol    = "-1"
    from_port   = 0
    to_port     = 0
    cidr_blocks = ["0.0.0.0/0"]
  }
  tags = { Name = "${local.name}-${each.key}" }
}
