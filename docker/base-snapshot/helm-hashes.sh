#!/usr/bin/env bash
# Write the Helm hash substitutions for one cluster index.
#
#   helm-hashes.sh <index> <k3s version> <base state.db> <output dir>
#
# k3s installs a chart again unless its release is labelled with the hash of the
# install Job, and the Job names the cluster's CIDRs (in NO_PROXY). So the base
# snapshot needs other labels for each pair of CIDRs. This lets k3s work them
# out: a server without an agent, on the base snapshot and with those CIDRs,
# creates the Jobs it would run.
#
# The output is a sed script for state.db, named after the CIDRs. A hash always
# has the same length, so replacing one in the database file is safe.
set -euo pipefail

INDEX="$1"
VERSION="$2"
STATE="$3"
OUT="$4"

# As in ClusterConfig::cluster_cidr, service_cidr and cluster_dns. k3dev looks
# the file up by its own CIDRs, so a mismatch means no base snapshot, not a
# wrong one.
PODS="10.$((42 + 2 * INDEX)).0.0/16"
SERVICES="10.$((43 + 2 * INDEX)).0.0/16"
DNS="10.$((43 + 2 * INDEX)).0.10"

NAME="k3dev-base-hashes-$INDEX"
trap 'docker rm -fv "$NAME" >/dev/null 2>&1 || true' EXIT
docker rm -fv "$NAME" >/dev/null 2>&1 || true

docker create --name "$NAME" --entrypoint /bin/k3s "rancher/k3s:$VERSION" server \
    --disable-agent \
    --cluster-cidr="$PODS" --service-cidr="$SERVICES" --cluster-dns="$DNS" \
    --disable=metrics-server --disable=servicelb --disable=runtimes \
    --disable=gateway-api-crd --disable-cloud-controller --disable-network-policy \
    --flannel-backend=none >/dev/null
# The directories come along, as the image has none of them yet
staging="$(mktemp -d)"
mkdir -p "$staging/k3s/server/db"
cp "$STATE" "$staging/k3s/server/db/state.db"
docker cp -q "$staging/k3s" "$NAME:/var/lib/rancher/"
rm -rf "$staging"
docker start "$NAME" >/dev/null

# <chart> <hash> for each install Job made for these CIDRs
job_hashes() {
    docker exec "$NAME" kubectl -n kube-system get jobs -o json 2>/dev/null | python3 -c '
import json, sys

cidrs = sys.argv[1]
for job in json.load(sys.stdin)["items"]:
    template = job["spec"]["template"]
    env = {e["name"]: e.get("value", "") for e in template["spec"]["containers"][0]["env"]}
    if env.get("NO_PROXY", "").endswith(cidrs):
        digest = template["metadata"]["annotations"]["helmcharts.helm.cattle.io/configHash"]
        # Cut to the length of a label, as in the release
        print(env["NAME"], digest.removeprefix("SHA256=")[:63])
' "$PODS,$SERVICES" 2>/dev/null || true
}

releases="$(python3 - "$STATE" <<'PY'
import re, sqlite3, sys

latest = {}
for name, value in sqlite3.connect(sys.argv[1]).execute("SELECT name, value FROM kine"):
    release = re.fullmatch(r".*/sh\.helm\.release\.v1\.(.+)\.v(\d+)", name)
    if release:
        chart, revision = release[1], int(release[2])
        digest = re.search(rb"helmcharts\.helm\.cattle\.io/configHash\x12.([0-9A-F]{63})", value)
        if not digest:
            sys.exit(f"no hash label on {name}")
        if revision > latest.get(chart, (0,))[0]:
            latest[chart] = (revision, digest[1].decode())
for chart, (_, digest) in sorted(latest.items()):
    print(chart, digest)
PY
)"
expected="$(wc -l <<< "$releases")"

# k3s exits when its API server has not got through its start-up checks within a
# minute, which a machine busy with many of these servers at once can bring
# about. Started again, it goes on with the datastore it has.
for _ in $(seq 1 180); do
    jobs="$(job_hashes)"
    [ "$(grep -c . <<< "$jobs")" -eq "$expected" ] && break
    [ "$(docker inspect -f '{{.State.Running}}' "$NAME")" = true ] || docker start "$NAME" >/dev/null
    sleep 1
done
[ "$(grep -c . <<< "$jobs")" -eq "$expected" ] || {
    docker logs --tail 40 "$NAME" >&2
    echo "k3s did not create the install Jobs for $PODS" >&2
    exit 1
}

script=""
while read -r chart old; do
    new="$(awk -v c="$chart" '$1 == c { print $2 }' <<< "$jobs")"
    [ "${#new}" -eq 63 ] || { echo "no hash for chart $chart at $PODS" >&2; exit 1; }
    # sed only finds a hash that is in one piece in the file
    grep -qa "$old" "$STATE" || { echo "hash of $chart is split in $STATE" >&2; exit 1; }
    # The base snapshot was made with index 0, whose hashes are known
    if [ "$INDEX" -eq 0 ] && [ "$old" != "$new" ]; then
        echo "hash of $chart differs from its own release" >&2
        exit 1
    fi
    script+="s/$old/$new/g"$'\n'
done <<< "$releases"

cidrs="$PODS-$SERVICES"
printf '%s' "$script" > "$OUT/${cidrs//\//_}.sed"
