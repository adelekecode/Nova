Nova's source has the files to run one server in a Kubernetes cluster, with a disk of its own. You can apply them as they are, or use the small Helm chart.

> [!IMPORTANT]
> These files are new. Try them on a cluster that you can throw away first, and [tell us](https://github.com/adelekecode/Nova/issues) what didn't work.

You need Kubernetes 1.25 or later, and a storage class whose disks belong to one machine at a time, such as the block storage of a cloud. Don't use a network file system such as NFS.

## Build an image

There is no released image yet. Build one from [the source](run#build-and-start-it), and push it to a registry that your cluster can read:

```bash
docker build --build-arg NOVA_COMMIT="$(git rev-parse HEAD)" --tag registry.example/nova:dev .
docker push registry.example/nova:dev
```

## Make a password

Nova makes one for you, and the cluster keeps it in a Secret:

```bash
umask 077
docker run --rm registry.example/nova:dev password > password
kubectl create secret generic nova --from-file=password
```

Keep the password in a safe place, and then delete the file `password`.

## Start it

Write the name of your image in place of `nova:dev` in `deploy/kubernetes/single.yaml`. If you want another size than 20 GiB for the disk or 2 GiB for the memory, change it there now: a disk can only grow later, and only with some storage classes. Then apply the file:

```bash tab="kubectl"
kubectl apply -f deploy/kubernetes/single.yaml
kubectl rollout status statefulset/nova
```
```bash tab="Helm"
helm install nova deploy/kubernetes/chart \
  --set image.repository=registry.example/nova --set existingSecret=nova
kubectl rollout status statefulset/nova
```

With Helm, you don't change any file: `--set` is for the image too, and [`values.yaml`](https://github.com/adelekecode/Nova/blob/main/deploy/kubernetes/chart/values.yaml) explains every value.

## Use it

`nova-cli` is in the image, and finds the password by itself:

```bash
kubectl exec -it nova-0 -- nova-cli
```

Programs in the same namespace connect to `nova:7422`, with the password. They use [Nova's commands](commands), a [Redis client](redis), or the packages for [Python](python), [Node.js](node), and [Rust](rust).

> [!WARNING]
> This connection isn't encrypted, so whoever can read on the network between your pods sees the password and the data. The chart can encrypt it, with a certificate in a Secret of the type `kubernetes.io/tls`: add `--set tls.secretName=` and its name. Programs then connect to `nova:7425`, and the certificate has to be for `nova`.

## What happens by itself

- **If Nova or its machine stops,** Kubernetes starts it again with the same disk, and it goes on with what was stored. If the machine doesn't answer at all, Kubernetes doesn't move the pod by itself, because Nova may still run there.
- **If Nova hangs,** Kubernetes notices at `/health` and restarts it. While Nova still reads its files after a start, `/ready` says so, and programs can't connect yet.
- **Nova uses less memory than the pod may have.** It sees the limit, and lowers its own to fit.

## A newer version

Push the new image with another tag, write that into the file, and apply it again. With Helm, use `helm upgrade` with the same values and the new `image.tag`. Nova writes everything to disk before it stops, and can't be reached until the new version has started.

## Keep another copy

The files don't make backups. Add a second volume, name its directory in the setting `backup_dir`, and run `nova-cli BACKUP START` in the pod regularly. In the chart, `extraVolumes`, `extraVolumeMounts`, and `settings.backup_dir` are for that. [Backups](https://github.com/adelekecode/Nova/blob/main/docs/OPERATIONS.md#backups) explains the rest.

## Remove it

`kubectl delete -f` with the same file, or `helm uninstall nova`, stops Nova and keeps the disk. This **deletes the data** too:

```bash
kubectl delete pvc -l app.kubernetes.io/name=nova
```

[The guide in the repository](https://github.com/adelekecode/Nova/blob/main/deploy/kubernetes/README.md) says more about each step.
