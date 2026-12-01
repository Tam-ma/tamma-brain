output "load_balancer_ipv4" {
  description = "Point the Cloudflare proxied (orange-cloud) A record here."
  value       = hcloud_load_balancer.gateway.ipv4
}

output "load_balancer_ipv6" {
  description = "Point the Cloudflare proxied AAAA record here."
  value       = hcloud_load_balancer.gateway.ipv6
}

output "control_plane_private_ip" {
  description = "k3s API on the private network."
  value       = local.cp_private_ip
}

output "control_plane_public_ipv4" {
  description = "Only reachable on 22/6443 from ssh_allowed_cidrs / api_allowed_cidrs (closed by default)."
  value       = hcloud_server.control_plane.ipv4_address
}

output "network_id" {
  value = hcloud_network.private.id
}

output "data_nodes" {
  description = "Fixed stateful nodes and the data service each one hosts."
  value       = { for k, s in hcloud_server.data : k => { name = s.name, data = var.data_nodes[k].data } }
}

output "autoscaled_pools" {
  description = "Cluster Autoscaler node groups (min/max)."
  value       = { for k, p in var.autoscaled_pools : k => "${p.min}-${p.max} x ${p.server_type}" }
}

output "kubeconfig_hint" {
  description = "How to fetch the admin kubeconfig (requires break-glass SSH or API CIDRs)."
  value       = "ssh root@${hcloud_server.control_plane.ipv4_address} cat /etc/rancher/k3s/k3s.yaml | sed 's/127.0.0.1/${hcloud_server.control_plane.ipv4_address}/' > kubeconfig"
}

output "cluster_addons_manifest" {
  description = "Rendered k3s add-ons manifest (incl. the Cluster Autoscaler node cloud-init). The control plane ignores user_data changes, so copy this to /var/lib/rancher/k3s/server/manifests/tamma-cluster-addons.yaml after changing node cloud-init (see docs/HETZNER-DEPLOYMENT.md, Log retention)."
  value       = local.cluster_addons
  sensitive   = true
}

output "log_retention_install_script" {
  description = "Self-contained installer for the 30-day log retention (same as node cloud-init). Run it on existing nodes; see docs/HETZNER-DEPLOYMENT.md, Log retention."
  value       = local.log_retention_install
}
