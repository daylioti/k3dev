# Get started

k3dev runs [K3s](https://k3s.io) in a Docker container on your machine. You
need Docker; the ingress controller and networking come with the cluster.
Step 5 and interactive shells also use
[kubectl](https://kubernetes.io/docs/tasks/tools/).

## 1. Set up Docker

On **Linux**, install [Docker Engine](https://docs.docker.com/engine/install/)
from Docker's repository or your distribution's package. Docker from the snap
store does not work: its confinement keeps the cluster's pods from starting.

Docker has to use the `cgroupfs` cgroup driver:

```bash
docker info | grep -i 'cgroup driver'
# Cgroup Driver: cgroupfs
```

If it says `systemd`, add the option below to `/etc/docker/daemon.json` (merge
it with what is already there) and restart Docker. Restarting Docker stops
running containers.

```json
{
  "exec-opts": ["native.cgroupdriver=cgroupfs"]
}
```

```bash
sudo systemctl restart docker
```

On **macOS**, Docker Desktop needs no setup.

## 2. Install k3dev

```bash
curl -fsSL https://raw.githubusercontent.com/daylioti/k3dev/main/install.sh | bash
```

The script picks the right build and installs it to `~/.local/bin`. In a
graphical session it also adds k3dev to the application launcher.

Other ways:

- a binary from the [releases page](https://github.com/daylioti/k3dev/releases).
  The `-musl` builds are static and have the terminal UI and CLI only; the
  others also contain the [desktop app](DESKTOP.md#which-binaries-include-it)
- [from source](DESKTOP.md#building-from-source)

After one of these, `k3dev desktop --install` adds k3dev to the applications
menu.

## 3. Start a cluster

Put a `k3dev.yml` in your project:

```yaml
infrastructure:
  cluster_name: "myapp"
  domain: "myapp.local"
```

Check that the machine is ready, then start:

```bash
k3dev preflight
k3dev start
```

The first start pulls the K3s image, sets up networking and ingress, and saves
a snapshot of the ready cluster. Later starts use what is already there. If
your system doesn't trust k3dev's certificate authority yet, the start asks for
your password to install it, so that HTTPS works in the browser.

The start also adds the cluster to your kubeconfig, as a context with the
cluster's name. If you already had a current context, it stays the current one,
so switch before you use `kubectl`:

```bash
kubectl config use-context myapp
```

## 4. Open it

```bash
k3dev            # terminal UI
k3dev desktop    # desktop app
```

In the terminal UI, `?` lists the keys, `:` opens the command palette and `g`
opens the service map. See [Keybindings](KEYBINDINGS.md) for the rest and
[Desktop app](DESKTOP.md) for what the window covers.

## 5. Deploy something

```bash
kubectl create deployment hello --image=quay.io/nginx/nginx-unprivileged
kubectl expose deployment hello --port=80 --target-port=8080
kubectl create ingress hello --rule='hello.myapp.local/*=hello:80'
```

Your system has to know the new host name. Open the terminal UI with `k3dev`
and press `H`: it asks for your password and adds the cluster's ingress hosts to
`/etc/hosts`. Then open `http://hello.myapp.local`.

`k3dev update-hosts` does the same from the command line. Run it without
`sudo`: it asks for your password itself.

## Next

- [Recordings demo](demo.md): measure what your app uses under load, change it,
  and compare
- [Configuration](CONFIGURATION.md): resource limits, custom commands, hooks,
  several clusters at once
- [CLI](CLI.md): every command, for scripts and CI
