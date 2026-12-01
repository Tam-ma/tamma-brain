# Zero-touch Hetzner Cloud footprint for tamma-brain:
#
#   Cloudflare (DNS/WAF/DDoS/TLS) ──443──▶ Hetzner LB ──private──▶ gateway nodes
#                                                         │
#              private network 10.42.0.0/16 ──────────────┼──▶ desktop cell nodes ─▶ postgres-desktop node
#                                                         ├──▶ saas cell nodes    ─▶ postgres-saas node
#                                                         └──▶ redis node
#
# * Every node boots from cloud-init and joins k3s on its own — no SSH needed.
# * The only public listener is the Load Balancer's 443. Node firewalls drop
#   all inbound public traffic (SSH / API stay closed unless CIDRs are set).
# * hcloud-ccm, hcloud-csi and the Cluster Autoscaler are installed by the
#   control plane's cloud-init via k3s' HelmChart controller; the autoscaler
#   creates and deletes gateway/desktop/saas nodes from the same cloud-init.

locals {
  cluster_label = { "tamma.dev/cluster" = var.cluster_name }

  # Fixed private addresses.
  lb_private_ip = cidrhost(var.network_cidr, 5)
  cp_private_ip = cidrhost(var.network_cidr, 10)

  # e.g. "10.42." — used by cloud-init to find the private interface.
  private_prefix = format("%s.", join(".", slice(split(".", cidrhost(var.network_cidr, 0)), 0, 2)))

  k3s_url = "https://${local.cp_private_ip}:6443"

  network_name  = "${var.cluster_name}-net"
  firewall_name = "${var.cluster_name}-nodes"

  # 30-day log retention (deploy/hetzner/log-retention): one gzipped
  # self-extracting script that writes the files and runs install.sh. Kept
  # compact because the agent cloud-init is nested (twice base64-encoded) in
  # the control plane's user_data, which Hetzner caps at 32 KiB: comment lines
  # (not the #! line) are stripped from the bundled files, and the Docker-only
  # docker-log-defaults.sh is left out (K3s nodes have no Docker). See
  # docs/HETZNER-DEPLOYMENT.md for the rendered size. A precondition on
  # hcloud_server.control_plane fails the plan if the limit is exceeded.
  log_retention_install = join("", concat(
    ["#!/bin/bash\nset -euo pipefail\nd=/usr/local/lib/tamma-log-retention\nmkdir -p \"$d\"\n"],
    [
      for f in sort(tolist(setsubtract(fileset("${path.module}/../log-retention", "*"), ["docker-log-defaults.sh"]))) :
      "cat > \"$d/${f}\" <<'TAMMA_EOF'\n${replace(file("${path.module}/../log-retention/${f}"), "/(?m)^[ \\t]*#([^!\\n].*)?\\n/", "")}TAMMA_EOF\n"
    ],
    ["exec bash \"$d/install.sh\"\n"],
  ))
  log_retention_install_gzb64 = base64gzip(local.log_retention_install)

  # Cloud-init for a k3s agent in a given pool (shared by tofu-managed data
  # nodes and autoscaler-managed pool nodes).
  agent_cloud_init = {
    for name, p in var.autoscaled_pools : name => templatefile("${path.module}/templates/agent.yaml.tftpl", {
      k3s_version    = var.k3s_version
      k3s_url        = local.k3s_url
      k3s_token      = random_password.k3s_token.result
      private_prefix = local.private_prefix
      labels         = ["tamma.dev/pool=${name}"]
      taints         = p.taint ? ["tamma.dev/pool=${name}:NoSchedule"] : []

      log_retention_install_gzb64 = local.log_retention_install_gzb64
    })
  }

  # HCLOUD_CLUSTER_CONFIG for the Cluster Autoscaler's Hetzner provider.
  autoscaler_cluster_config = base64encode(jsonencode({
    imagesForArch = { amd64 = var.image, arm64 = var.image }
    nodeConfigs = {
      for name, p in var.autoscaled_pools : name => {
        cloudInit = local.agent_cloud_init[name]
        labels    = { "tamma.dev/pool" = name }
        taints = p.taint ? [{
          key    = "tamma.dev/pool"
          value  = name
          effect = "NoSchedule"
        }] : []
      }
    }
  }))

  # hcloud secret, CCM, CSI and Cluster Autoscaler (incl. the agent
  # cloud-init above). Applied by k3s from the control plane's manifests dir.
  # The autoscaler config goes in as stringData: it is already base64, and a
  # second encoding would make the user_data about a quarter larger.
  cluster_addons = templatefile("${path.module}/templates/cluster-addons.yaml.tftpl", {
    hcloud_token_b64 = base64encode(var.hcloud_token)
    network_b64      = base64encode(local.network_name)
    cluster_config   = local.autoscaler_cluster_config
    cluster_cidr     = var.cluster_cidr
    image            = var.image
    network_name     = local.network_name
    firewall_name    = local.firewall_name
    ssh_key          = length(var.ssh_key_names) > 0 ? var.ssh_key_names[0] : ""
    location         = var.location
    pools            = var.autoscaled_pools
  })

  # Control-plane cloud-init. Size-checked in hcloud_server.control_plane.
  control_plane_user_data = templatefile("${path.module}/templates/control-plane.yaml.tftpl", {
    k3s_version     = var.k3s_version
    k3s_token       = random_password.k3s_token.result
    node_ip         = local.cp_private_ip
    private_prefix  = local.private_prefix
    cluster_cidr    = var.cluster_cidr
    service_cidr    = var.service_cidr
    manifests_gzb64 = base64gzip(local.cluster_addons)

    log_retention_install_gzb64 = local.log_retention_install_gzb64
  })
}

# ---------------------------------------------------------------------------
# Secrets generated at apply time (kept only in encrypted state)
# ---------------------------------------------------------------------------

resource "random_password" "k3s_token" {
  length  = 48
  special = false
}

# ---------------------------------------------------------------------------
# Network + firewall
# ---------------------------------------------------------------------------

resource "hcloud_network" "private" {
  name     = local.network_name
  ip_range = var.network_cidr
  labels   = local.cluster_label
}

resource "hcloud_network_subnet" "nodes" {
  network_id   = hcloud_network.private.id
  type         = "cloud"
  network_zone = var.network_zone
  ip_range     = var.network_cidr
}

# Hetzner firewalls filter public interfaces only; private-network traffic
# (LB → nodes, node ↔ node) is governed by Kubernetes NetworkPolicies.
# No inbound rule = all inbound public traffic dropped.
resource "hcloud_firewall" "nodes" {
  name   = local.firewall_name
  labels = local.cluster_label

  dynamic "rule" {
    for_each = length(var.ssh_allowed_cidrs) > 0 ? [1] : []
    content {
      description = "break-glass SSH"
      direction   = "in"
      protocol    = "tcp"
      port        = "22"
      source_ips  = var.ssh_allowed_cidrs
    }
  }

  dynamic "rule" {
    for_each = length(var.api_allowed_cidrs) > 0 ? [1] : []
    content {
      description = "Kubernetes API (operators)"
      direction   = "in"
      protocol    = "tcp"
      port        = "6443"
      source_ips  = var.api_allowed_cidrs
    }
  }

  apply_to {
    label_selector = "tamma.dev/cluster=${var.cluster_name}"
  }
}

resource "hcloud_placement_group" "spread" {
  name   = "${var.cluster_name}-spread"
  type   = "spread"
  labels = local.cluster_label
}

# ---------------------------------------------------------------------------
# Control plane
# ---------------------------------------------------------------------------

resource "hcloud_server" "control_plane" {
  name               = "${var.cluster_name}-cp-1"
  server_type        = var.control_plane_type
  image              = var.image
  location           = var.location
  placement_group_id = hcloud_placement_group.spread.id
  ssh_keys           = var.ssh_key_names
  firewall_ids       = [hcloud_firewall.nodes.id]
  labels             = merge(local.cluster_label, { "tamma.dev/role" = "control-plane" })

  user_data = local.control_plane_user_data

  network {
    network_id = hcloud_network.private.id
    ip         = local.cp_private_ip
  }

  public_net {
    ipv4_enabled = true
    ipv6_enabled = true
  }

  depends_on = [hcloud_network_subnet.nodes]

  lifecycle {
    # Rotating the token or addons must not silently rebuild the control plane.
    ignore_changes = [user_data, ssh_keys, image]

    # Hetzner rejects user_data over 32 KiB. The control plane's carries the
    # add-ons manifest, which nests every pool's agent cloud-init.
    precondition {
      condition     = length(local.control_plane_user_data) <= 32768
      error_message = "Control-plane user_data is over Hetzner's 32 KiB limit (too many autoscaled pools?). Shrink the node cloud-init or install node pieces another way."
    }
    precondition {
      condition     = alltrue([for c in values(local.agent_cloud_init) : length(c) <= 32768])
      error_message = "An autoscaled pool's node cloud-init is over Hetzner's 32 KiB user_data limit."
    }
  }
}

# ---------------------------------------------------------------------------
# Fixed data nodes (Redis, per-pool Postgres)
# ---------------------------------------------------------------------------

resource "hcloud_server" "data" {
  for_each = var.data_nodes

  name               = "${var.cluster_name}-${each.key}"
  server_type        = each.value.server_type
  image              = var.image
  location           = var.location
  placement_group_id = hcloud_placement_group.spread.id
  ssh_keys           = var.ssh_key_names
  firewall_ids       = [hcloud_firewall.nodes.id]
  labels = merge(local.cluster_label, {
    "tamma.dev/role" = "data"
    "tamma.dev/data" = each.value.data
  })

  user_data = templatefile("${path.module}/templates/agent.yaml.tftpl", {
    k3s_version    = var.k3s_version
    k3s_url        = local.k3s_url
    k3s_token      = random_password.k3s_token.result
    private_prefix = local.private_prefix
    labels         = ["tamma.dev/pool=data", "tamma.dev/data=${each.value.data}"]
    taints         = ["tamma.dev/data=${each.value.data}:NoSchedule"]

    log_retention_install_gzb64 = local.log_retention_install_gzb64
  })

  network {
    network_id = hcloud_network.private.id
  }

  public_net {
    ipv4_enabled = true
    ipv6_enabled = true
  }

  depends_on = [hcloud_network_subnet.nodes, hcloud_server.control_plane]

  lifecycle {
    ignore_changes = [user_data, ssh_keys, image]
  }
}

# ---------------------------------------------------------------------------
# Public entry point: Hetzner Load Balancer (only public listener: 443)
# ---------------------------------------------------------------------------

resource "hcloud_uploaded_certificate" "origin" {
  name        = "${var.cluster_name}-origin"
  certificate = var.origin_certificate_pem
  private_key = var.origin_private_key_pem
  labels      = local.cluster_label

  lifecycle {
    create_before_destroy = true
  }
}

resource "hcloud_load_balancer" "gateway" {
  name               = "${var.cluster_name}-gateway"
  load_balancer_type = "lb11"
  location           = var.location
  labels             = local.cluster_label

  algorithm {
    type = "least_connections"
  }
}

resource "hcloud_load_balancer_network" "gateway" {
  load_balancer_id = hcloud_load_balancer.gateway.id
  network_id       = hcloud_network.private.id
  ip               = local.lb_private_ip
  depends_on       = [hcloud_network_subnet.nodes]
}

# Autoscaler-created gateway nodes carry `hcloud/node-group=gateway`, so new
# capacity joins the LB automatically.
resource "hcloud_load_balancer_target" "gateway_nodes" {
  type             = "label_selector"
  load_balancer_id = hcloud_load_balancer.gateway.id
  label_selector   = "hcloud/node-group=gateway"
  use_private_ip   = true
  depends_on       = [hcloud_load_balancer_network.gateway]
}

resource "hcloud_load_balancer_service" "https" {
  load_balancer_id = hcloud_load_balancer.gateway.id
  protocol         = "https"
  listen_port      = 443
  # NodePort of the `gateway` Service (deploy/hetzner/k8s/gateway-deployment.yaml).
  destination_port = 30080

  http {
    certificates    = [hcloud_uploaded_certificate.origin.id]
    redirect_http   = false
    sticky_sessions = false
  }

  health_check {
    protocol = "http"
    port     = 30080
    interval = 10
    timeout  = 5
    retries  = 3
    http {
      path         = "/readyz"
      status_codes = ["200"]
    }
  }
}
