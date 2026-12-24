#!/usr/bin/env bash
# Build the base snapshot for one k3s version: the datastore of a cluster with
# everything k3dev sets up already installed, see distill.py for what stays.
#
#   build.sh <k3dev binary> <k3s version> <output dir>
#
# Writes state.db, objects.yaml and helm-hashes/. The cluster comes from k3dev itself, so the
# flags and Helm values are the ones it uses later. The result is the same for
# every architecture.
#
# Needs Docker with the cgroupfs driver, kubectl, python3 and sudo (the
# datastore is in a Docker volume).
set -euo pipefail

K3DEV="$(realpath "$1")"
VERSION="$2"
mkdir -p "$3"
OUT="$(realpath "$3")"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

CLUSTER=k3dev-base
WORK="$(mktemp -d)"
# k3dev keeps its state, certificates and the kubeconfig in the home directory
export HOME="$WORK/home"
mkdir -p "$HOME"

# The upstream image: the one being built has no base snapshot yet, and an
# earlier one would only copy itself
cat > "$WORK/k3dev.yml" <<YAML
infrastructure:
  cluster_name: $CLUSTER
  cluster_index: 0
  domain: base.local
  k3s_version: "$VERSION"
  k3s_image_repo: rancher/k3s
  api_port: 16443
  http_port: 18081
  https_port: 18444
  additional_ports: []
  router:
    enabled: false
  speedup:
    use_snapshot: false
YAML

cleanup() {
    "$K3DEV" -c "$WORK/k3dev.yml" destroy --all >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

"$K3DEV" -c "$WORK/k3dev.yml" start

kc() { kubectl --kubeconfig "$HOME/.k3dev/kubeconfig/$CLUSTER.yaml" -n kube-system "$@"; }

# start returns while the chart may still be upgrading to k3dev's values, which
# show in the node port
echo "Waiting for the Helm installs to settle..."
settled=0
for _ in $(seq 1 150); do
    if [ "$(kc get svc traefik -o jsonpath='{.spec.ports[0].nodePort}' 2>/dev/null)" = 80 ] &&
        ! kc get jobs -o jsonpath='{range .items[*]}{.status.succeeded}{"\n"}{end}' | grep -qv '^1$'; then
        settled=$((settled + 1))
        [ "$settled" -ge 5 ] && break
    else
        settled=0
    fi
    sleep 2
done
[ "$settled" -ge 5 ] || { kc get all; echo "the cluster did not settle" >&2; exit 1; }
kc rollout status deploy/traefik --timeout=120s

# The objects of the Traefik release that distill.py leaves out, as Helm
# applied them: without what the cluster added
kc get deploy/traefik svc/traefik -o json | python3 -c '
import json, sys

items = json.load(sys.stdin)["items"]
for item in items:
    meta = item["metadata"]
    meta["annotations"].pop("deployment.kubernetes.io/revision", None)
    item["metadata"] = {k: meta[k] for k in ("name", "namespace", "labels", "annotations")}
    item.pop("status", None)
    for field in ("clusterIP", "clusterIPs", "ipFamilies"):
        item["spec"].pop(field, None)
json.dump({"apiVersion": "v1", "kind": "List", "items": items}, sys.stdout, indent=1)
' > "$OUT/objects.yaml"

# A clean stop, so everything is in the database file
docker stop --time 60 "$CLUSTER-server" >/dev/null
DATA="$(docker volume inspect -f '{{.Mountpoint}}' "$CLUSTER-rancher-data")"
sudo cp -r "$DATA/server/db" "$WORK/db"
sudo chown -R "$(id -u):$(id -g)" "$WORK/db"

rm -f "$OUT/state.db"
python3 "$HERE/distill.py" "$WORK/db/state.db" "$OUT/state.db"

# For every index k3dev assigns (MAX_INDEX in src/cluster/registry.rs)
echo "Working out the Helm hashes of each cluster index..."
rm -rf "$OUT/helm-hashes"
mkdir "$OUT/helm-hashes"
seq 0 100 | xargs -P "$((2 * $(nproc)))" -I{} \
    "$HERE/helm-hashes.sh" {} "$VERSION" "$OUT/state.db" "$OUT/helm-hashes"

chmod -R a+rX "$OUT"
ls -l "$OUT"
