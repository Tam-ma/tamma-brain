# ---------------------------------------------------------------------------
# Credentials (supply via TF_VAR_* / an untracked *.auto.tfvars — never commit)
# ---------------------------------------------------------------------------

variable "hcloud_token" {
  description = "Hetzner Cloud API token (read/write) for this project. Also handed to hcloud-ccm, hcloud-csi and the cluster autoscaler inside the cluster."
  type        = string
  sensitive   = true
}

variable "state_passphrase" {
  description = "Passphrase for OpenTofu state/plan encryption (>= 16 chars)."
  type        = string
  sensitive   = true

  validation {
    condition     = length(var.state_passphrase) >= 16
    error_message = "state_passphrase must be at least 16 characters."
  }
}

variable "origin_certificate_pem" {
  description = "PEM certificate the Load Balancer presents to Cloudflare (e.g. a Cloudflare Origin CA certificate for the API hostname)."
  type        = string
  sensitive   = true
}

variable "origin_private_key_pem" {
  description = "PEM private key matching origin_certificate_pem."
  type        = string
  sensitive   = true
}

# ---------------------------------------------------------------------------
# Placement
# ---------------------------------------------------------------------------

variable "cluster_name" {
  description = "Prefix for every Hetzner resource; also the `tamma.dev/cluster` label."
  type        = string
  default     = "tamma-brain"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,30}$", var.cluster_name))
    error_message = "cluster_name must be lowercase alphanumeric/dashes, 2-31 chars."
  }
}

variable "location" {
  description = "Hetzner location for every server (fsn1, nbg1, hel1, ...). One location keeps the gateway→cell hop on the same LAN (~0.3 ms)."
  type        = string
  default     = "fsn1"
}

variable "network_zone" {
  description = "Network zone matching `location` (eu-central for fsn1/nbg1/hel1)."
  type        = string
  default     = "eu-central"
}

variable "network_cidr" {
  description = "Private network range. Cells, Postgres and Redis are only reachable on this network."
  type        = string
  default     = "10.42.0.0/16"
}

variable "cluster_cidr" {
  description = "Kubernetes pod CIDR. Must not overlap network_cidr (k3s' default 10.42.0.0/16 would)."
  type        = string
  default     = "10.244.0.0/16"
}

variable "service_cidr" {
  description = "Kubernetes service CIDR."
  type        = string
  default     = "10.96.0.0/16"
}

variable "image" {
  description = "Server image for every node."
  type        = string
  default     = "ubuntu-24.04"
}

variable "k3s_version" {
  description = "Pinned k3s release installed by cloud-init on every node."
  type        = string
  default     = "v1.31.4+k3s1"
}

# ---------------------------------------------------------------------------
# Node pools
# ---------------------------------------------------------------------------

variable "control_plane_type" {
  description = "Server type for the k3s control plane."
  type        = string
  default     = "cpx21"
}

variable "autoscaled_pools" {
  description = <<-EOT
    Node pools owned by the Cluster Autoscaler (zero-touch scale-out/in). Each
    key becomes the `hcloud/node-group` and `tamma.dev/pool` label. `taint`
    reserves the pool for its workloads (cell pools never share nodes).
  EOT
  type = map(object({
    server_type = string
    min         = number
    max         = number
    taint       = bool
  }))
  default = {
    gateway = { server_type = "cpx21", min = 2, max = 6, taint = false }
    desktop = { server_type = "ccx23", min = 2, max = 10, taint = true }
    saas    = { server_type = "ccx23", min = 2, max = 10, taint = true }
  }

  validation {
    condition     = alltrue([for k, p in var.autoscaled_pools : p.min >= 1 && p.max >= p.min])
    error_message = "Every pool needs 1 <= min <= max."
  }
}

variable "data_nodes" {
  description = <<-EOT
    Fixed (non-autoscaled) nodes for stateful services. Each runs exactly one
    data service, selected by the `tamma.dev/data` node label, and is tainted
    so nothing else lands on it.
  EOT
  type = map(object({
    server_type = string
    data        = string # redis | postgres-desktop | postgres-saas
  }))
  default = {
    redis      = { server_type = "cpx21", data = "redis" }
    pg-desktop = { server_type = "cpx31", data = "postgres-desktop" }
    pg-saas    = { server_type = "cpx31", data = "postgres-saas" }
  }
}

# ---------------------------------------------------------------------------
# Break-glass access (closed by default)
# ---------------------------------------------------------------------------

variable "ssh_key_names" {
  description = "Existing Hetzner SSH key names to install for break-glass access. Empty = no SSH keys."
  type        = list(string)
  default     = []
}

variable "ssh_allowed_cidrs" {
  description = "Source CIDRs allowed to reach SSH (22) on node public IPs. Empty = closed."
  type        = list(string)
  default     = []
}

variable "api_allowed_cidrs" {
  description = "Source CIDRs allowed to reach the Kubernetes API (6443) on the control plane public IP. Empty = closed."
  type        = list(string)
  default     = []
}
