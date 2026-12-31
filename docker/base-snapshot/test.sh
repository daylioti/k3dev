#!/usr/bin/env bash
# Check that new clusters start from an image's base snapshot.
#
#   test.sh <k3dev binary> <image repository> <k3s version>
#
# Starts two clusters, so with different CIDRs, and checks that Traefik serves
# without k3s having installed anything, and that they share no credentials.
set -euo pipefail

K3DEV="$(realpath "$1")"
REPO="$2"
VERSION="$3"

WORK="$(mktemp -d)"
export HOME="$WORK/home"
mkdir -p "$HOME"

config() { # <index>
    cat > "$WORK/$1.yml" <<YAML
infrastructure:
  cluster_name: k3dev-base-test-$1
  cluster_index: $1
  domain: base-test-$1.local
  k3s_version: "$VERSION"
  k3s_image_repo: "$REPO"
  api_port: $((16443 + $1))
  http_port: $((18081 + $1))
  https_port: $((18444 + $1))
  additional_ports: []
  router:
    enabled: false
YAML
}

cleanup() {
    for config in "$WORK"/*.yml; do
        "$K3DEV" -c "$config" destroy --all >/dev/null 2>&1 || true
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    kc get pods,jobs,svc -o wide >&2 || true
    kc get events >&2 || true
    # What the API cannot say once a server is gone
    docker ps -a --filter name=k3dev-base-test- --format '{{.Names}}: {{.Status}}' >&2 || true
    for server in k3dev-base-test-0-server k3dev-base-test-7-server; do
        echo "--- $server" >&2
        docker logs --tail 40 "$server" >&2 || true
    done
    exit 1
}

for index in 0 7; do
    config "$index"
    cluster="k3dev-base-test-$index"
    kc() { kubectl --kubeconfig "$HOME/.k3dev/kubeconfig/$cluster.yaml" -n kube-system "$@"; }

    "$K3DEV" -c "$WORK/$index.yml" start
    for deployment in coredns local-path-provisioner traefik; do
        kc rollout status "deploy/$deployment" --timeout=120s || fail "$deployment is not ready"
    done

    code=""
    for _ in $(seq 1 30); do
        code="$(curl -sk -o /dev/null -w '%{http_code}' \
            --resolve "traefik.base-test-$index.local:$((18444 + index)):127.0.0.1" \
            "https://traefik.base-test-$index.local:$((18444 + index))/dashboard/" || true)"
        [ "$code" = 200 ] && break
        sleep 1
    done
    [ "$code" = 200 ] || fail "the Traefik dashboard answers $code"

    # Time for k3s to look at the charts
    sleep 10
    [ -z "$(kc get events -o name --field-selector reason=ApplyJob)" ] ||
        fail "k3s installed the charts again"
    [ -z "$(kc get pods -o name | grep -E 'helm-(install|delete)-' || true)" ] ||
        fail "a Helm install or uninstall ran"
    # k3s removes the pod of a finished uninstall, its events stay
    [ -z "$(kc get events -o name | grep helm-delete- || true)" ] || fail "a Helm uninstall ran"
    [ -z "$(kc get runtimeclasses -o name)" ] || fail "the cluster has RuntimeClasses"
done

for file in server/token server/tls/server-ca.key server/tls/client-ca.key server/tls/service.key; do
    sums="$(for index in 0 7; do
        docker exec "k3dev-base-test-$index-server" sha256sum "/var/lib/rancher/k3s/$file"
    done | cut -d' ' -f1 | sort -u | wc -l)"
    [ "$sums" = 2 ] || fail "both clusters have the same $file"
done
echo "PASS: clusters start from the base snapshot"
