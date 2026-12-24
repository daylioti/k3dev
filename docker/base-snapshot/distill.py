#!/usr/bin/env python3
"""Reduce a k3s datastore to the part that is the same for every cluster.

    distill.py <state.db of a stopped cluster> <output state.db>

The output goes into a public image, so this is an allow-list: whatever is not
named in KEEP stays out. In particular that drops the cluster's CAs (the
/bootstrap row), certificates, tokens and node passwords. Everything dropped is
created again by k3s, its controllers or k3dev when a cluster starts.
"""

import re
import sqlite3
import sys

KEEP = [
    r"/registry/apiextensions\.k8s\.io/customresourcedefinitions/.+",
    r"/registry/(clusterroles|clusterrolebindings|roles|rolebindings)/.+",
    r"/registry/(namespaces|serviceaccounts)/.+",
    r"/registry/(priorityclasses|runtimeclasses|storageclasses|ingressclasses)/.+",
    r"/registry/(prioritylevelconfigurations|flowschemas)/.+",
    r"/registry/validatingadmissionpolic(ies|ybindings)/.+",
    # The installed charts. A chart whose finished Job is missing is installed
    # again, and Helm looks for its releases in the secrets.
    r"/registry/helm\.cattle\.io/(helmcharts|helmchartconfigs)/kube-system/.+",
    r"/registry/jobs/kube-system/helm-install-.+",
    r"/registry/configmaps/kube-system/chart-content-.+",
    r"/registry/secrets/kube-system/(chart-values-|sh\.helm\.release\.v1\.).+",
    r"/registry/traefik\.io/tlsstores/kube-system/default",
    # The datastore's own bookkeeping row
    r"compact_rev_key",
]

# Must not appear in any value that is kept
SECRET = re.compile(
    rb"-----BEGIN|LS0tLS1CRUdJTi|eyJhbGciOi|K10[0-9a-f]{64}|node-password"
)


def main(source, target):
    keep = re.compile("|".join(f"(?:{p})" for p in KEEP))
    db = sqlite3.connect(source)
    db.create_function("keep", 1, lambda name: keep.fullmatch(name) is not None)
    last = db.execute("SELECT MAX(id) FROM kine").fetchone()[0]

    # The current version of each kept key, without its history
    db.execute(
        """DELETE FROM kine WHERE NOT keep(name) OR deleted != 0
           OR id NOT IN (SELECT MAX(id) FROM kine GROUP BY name)"""
    )
    db.execute("UPDATE kine SET old_value = NULL")
    # The dropped history counts as compacted, and new revisions go on after it
    db.execute(
        "UPDATE kine SET prev_revision = ? WHERE name = 'compact_rev_key'", (last,)
    )
    db.commit()
    db.execute("PRAGMA journal_mode = DELETE")
    # Rewrites the file: deleted rows stay readable in its free pages otherwise
    db.execute("VACUUM INTO ?", (target,))
    db.close()

    check(target)


def check(path):
    db = sqlite3.connect(path)
    rows = db.execute("SELECT name, value FROM kine").fetchall()
    leaks = [name for name, value in rows if SECRET.search(value or b"")]
    if leaks:
        sys.exit("secrets in the base snapshot: " + ", ".join(leaks))
    if SECRET.search(open(path, "rb").read()):
        sys.exit("secrets in the base snapshot file outside its rows")

    # A k3s release that renames any of these would leave a base snapshot that
    # still works but saves nothing
    names = [name for name, _ in rows]
    for prefix in (
        "/registry/apiextensions.k8s.io/customresourcedefinitions/ingressroutes.traefik.io",
        "/registry/helm.cattle.io/helmcharts/kube-system/traefik",
        "/registry/helm.cattle.io/helmchartconfigs/kube-system/traefik",
        "/registry/jobs/kube-system/helm-install-traefik",
        "/registry/secrets/kube-system/sh.helm.release.v1.traefik.",
        "/registry/clusterroles/",
    ):
        if not any(name.startswith(prefix) for name in names):
            sys.exit(f"missing from the base snapshot: {prefix}")
    print(f"kept {len(rows)} objects")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
