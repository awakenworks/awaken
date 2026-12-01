# Awaken Agents Helm Chart

Official Kubernetes Helm chart for [Awaken Agents](../../../README.md). Supports
two deployment topologies using the signed GHCR release images:

- `topology: all-in-one` — single `ghcr.io/awakenworks/awaken` Deployment with a
  PersistentVolumeClaim for local evaluation or single-node operation.
- `topology: split` — independently scaled `ghcr.io/awakenworks/awaken-control`,
  `ghcr.io/awakenworks/awaken-coordinator`, and database-free
  `ghcr.io/awakenworks/awaken-worker` Deployments with least-privilege RBAC,
  PodDisruptionBudgets, optional NetworkPolicies, and pre-upgrade `database migrate`
  hook Jobs.

## Install from OCI registry

```sh
helm install awaken oci://ghcr.io/awakenworks/charts/awaken \
  --version 1.0.0 \
  --namespace awaken --create-namespace
```

Or install directly from a source checkout:

```sh
helm install awaken deploy/charts/awaken \
  --namespace awaken --create-namespace
```

## Split production topology

1. **Create PostgreSQL databases and Kubernetes Secrets** (`control.toml`,
   `coordinator.toml`, `worker.toml`, and role-scoped auth secrets holding
   `seal-key`, `registration-token`, and `control-service-token`). Never put
   plaintext secrets in Helm `values.yaml`.
2. **Initialize empty shared databases once** before starting application Pods:

```sh
kubectl run awaken-init-control --rm -it --restart=Never -n awaken \
  --image=ghcr.io/awakenworks/awaken-control:v1.0.0 -- \
  database migrate --config /etc/awaken/control.toml \
  --initialize-installation --initialization-reference initial-k8s-install
```

(Repeat for `awaken-coordinator:v1.0.0` with `/etc/awaken/coordinator.toml`.)

3. **Install or upgrade the split release**:

```sh
helm upgrade --install awaken oci://ghcr.io/awakenworks/charts/awaken \
  --version 1.0.0 \
  --namespace awaken --create-namespace \
  --set topology=split \
  --set control.existingConfigSecret=awaken-control-config \
  --set control.existingAuthSecret=awaken-control-auth \
  --set coordinator.existingConfigSecret=awaken-coordinator-config \
  --set coordinator.existingAuthSecret=awaken-coordinator-auth \
  --set worker.existingConfigSecret=awaken-worker-config \
  --set networkPolicy.enabled=true
```

Subsequent `helm upgrade` runs automatically execute `control-migrate` and
`coordinator-migrate` pre-upgrade hook Jobs before rolling application Pods.

## Validate locally

```sh
helm lint deploy/charts/awaken
helm template awaken deploy/charts/awaken
helm template awaken deploy/charts/awaken \
  --set topology=split \
  --set control.existingConfigSecret=awaken-control-config \
  --set control.existingAuthSecret=awaken-control-auth \
  --set coordinator.existingConfigSecret=awaken-coordinator-config \
  --set coordinator.existingAuthSecret=awaken-coordinator-auth \
  --set worker.existingConfigSecret=awaken-worker-config \
  --set networkPolicy.enabled=true \
  --set ingress.enabled=true
```
