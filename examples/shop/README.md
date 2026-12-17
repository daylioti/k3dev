# The demo shop

The app behind the [recordings demo](https://daylioti.github.io/k3dev/demo): an
nginx front end, an `api` that ranks the product catalogue on every request,
and Redis. With `CACHE=on` the api keeps the finished answer in Redis for a
minute.

Needs k3dev, Docker, `kubectl` and [hey](https://github.com/rakyll/hey).

```bash
cd examples/shop
docker build -t shop/api:1 api     # the cluster uses the host's images
k3dev start
kubectl config use-context shop
kubectl apply -f shop.yaml
k3dev                              # press H to add shop.test to /etc/hosts, then quit

k3dev record run --name before -- hey -n 6000 -c 20 -q 10 http://shop.test/api/products
kubectl -n shop set env deploy/api CACHE=on
kubectl -n shop rollout status deploy/api
k3dev record run --name after -- hey -n 6000 -c 20 -q 10 http://shop.test/api/products
k3dev record compare before after
```

`k3dev destroy --all` removes the cluster and its snapshot.
