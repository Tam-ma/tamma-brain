terraform {
  # OpenTofu >= 1.8 (state encryption with early-evaluated variables).
  # Terraform users: remove the `encryption` block below and use an encrypted
  # remote backend instead — the rest of the module is provider-compatible.
  required_version = ">= 1.8.0"

  required_providers {
    hcloud = {
      source  = "hetznercloud/hcloud"
      version = "~> 1.49"
    }
    random = {
      source  = "hashicorp/random"
      version = "~> 3.6"
    }
  }

  # State and plans contain the k3s join token, the Hetzner API token used by
  # the in-cluster controllers and the origin TLS key: always encrypt them.
  encryption {
    key_provider "pbkdf2" "state" {
      passphrase = var.state_passphrase
    }
    method "aes_gcm" "state" {
      keys = key_provider.pbkdf2.state
    }
    state {
      method   = method.aes_gcm.state
      enforced = true
    }
    plan {
      method   = method.aes_gcm.state
      enforced = true
    }
  }
}

provider "hcloud" {
  token = var.hcloud_token
}
