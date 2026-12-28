# Nova on Kubernetes

| File | What it starts |
| --- | --- |
| [`single.yaml`](single.yaml) | One server with its disk |
| [`primary-and-replicas.yaml`](primary-and-replicas.yaml) | A primary and two replicas, each with a disk of its own |
| [`backups.yaml`](backups.yaml), [`restore.yaml`](restore.yaml) | A [backup every night](#backups), and a job that restores one |
| [`chart`](chart) | A small Helm chart for both, which can also encrypt connections |

> [!IMPORTANT]
> **Automatic failover is off in all of them, and there is no operator.** Kubernetes starts a server that crashed again,
> with the same disk. But if the primary is lost for good, no server accepts writes until you
> [promote a replica](#when-the-primary-is-gone).

> [!NOTE]
> **This was only tested on a small cluster on one machine.** A test there follows this guide when these files change, and
> once a week: one server, replicas, a promotion, and the chart with encryption. Try it on a cluster that you can throw
> away first, and [say what didn't work](https://github.com/adelekecode/Nova/issues).

It needs Kubernetes 1.25 or later, and a storage class whose disks belong to one machine at a time, such as a cloud's
block storage. Don't use a network file system such as NFS.

## 1. An image

Nova has no released image yet. Build one, and push it to a registry that your cluster can read:

```bash
docker build --build-arg NOVA_COMMIT="$(git rev-parse HEAD)" --tag registry.example/nova:dev .
docker push registry.example/nova:dev
```

Then write that name in place of `nova:dev` in the manifests.

## 2. A Secret with the password

The password is made by you, and is in no file of this repository. For one server:

```bash
umask 077
docker run --rm registry.example/nova:dev password > password
kubectl create secret generic nova --from-file=password
```

Replicas need a second one, for a user who may only replicate. The database keeps its hash in `users.toml`, and the
replicas send the password itself:

```bash
umask 077
docker run --rm registry.example/nova:dev password > password
docker run --rm registry.example/nova:dev password --user replica --rights replicate > new-user
sed -n '2s/^# //p' new-user > replica-password
grep -v '^#' new-user > users.toml
kubectl create secret generic nova --from-file=password --from-file=users.toml --from-file=replica-password
rm new-user replica-password
```

Keep the password in a safe place, and delete the file. [More users](../../docs/OPERATIONS.md#users) go into
`users.toml`. After a change of the Secret, Kubernetes updates the files within a minute or two, and Nova uses them about
20 seconds later, without a restart.

## 3. Start it

```bash
kubectl apply -f deploy/kubernetes/single.yaml  # or primary-and-replicas.yaml
kubectl rollout status statefulset/nova
kubectl exec -it nova-0 -- nova-cli             # it knows the password already
```

Or with Helm:

```bash
helm install nova deploy/kubernetes/chart \
  --set image.repository=registry.example/nova --set existingSecret=nova
```

For replicas, add `--set replicas=2`, and either a [certificate](#encryption) or
`--set replication.allowUnencrypted=true`. [`values.yaml`](chart/values.yaml) explains every value.

Programs in the same namespace then connect to these addresses:

| Address | Leads to |
| --- | --- |
| `nova:7422` | The server that accepts writes |
| `nova-read:7422` | Every server that is ready, for reads that may be [a little older](../../docs/COMMANDS.md#what-a-client-sees-on-a-replica). Only with replicas |

The disks have 20 GiB, and each server 2 GiB of memory. Change both before the first start, since a disk can only grow
later, and only with some storage classes. Nova sees the limit of the memory and [lowers its own to
fit](../../docs/OPERATIONS.md#when-memory-gets-short).

**From one server to replicas:** make `users.toml` and `replica-password` as [above](#2-a-secret-with-the-password), and
add them to the Secret. The password in it stays. Then apply the other file over `single.yaml`. The data stays too, and
the server starts again once.

```bash
kubectl create secret generic nova --from-file=users.toml --from-file=replica-password \
  --dry-run=client --output=yaml | kubectl apply --server-side -f -
kubectl apply -f deploy/kubernetes/primary-and-replicas.yaml
```

## What Kubernetes asks Nova

| Question | Path | What happens |
| --- | --- | --- |
| Does it have to be restarted? | `/health` on port 7423 | It fails only for what a restart repairs. It answers while Nova still reads its log, so a long start is no reason to stop it |
| Can it answer? | `/ready` on port 7423 | Until then, no Service leads there. A replica isn't ready before it has the data of its primary |

On `SIGTERM`, Nova gives clients up to 5 seconds and then writes everything in memory to disk. It has 120 seconds for
that before Kubernetes kills it. If that isn't enough, it reads the rest from its log at the next start.

`/metrics` and `/status` on the same port need a user with the right `read`.
[Monitoring](../../docs/OPERATIONS.md#monitoring) says how to give Prometheus one. No Service leads to this port,
because each pod has metrics of its own. Prometheus finds the pods by itself, and reads them with:

```yaml
scrape_configs:
  - job_name: nova
    kubernetes_sd_configs:
      - role: pod
    relabel_configs:
      - source_labels: [__meta_kubernetes_pod_label_app_kubernetes_io_name, __meta_kubernetes_pod_container_port_number]
        regex: nova;7423
        action: keep
      - source_labels: [__meta_kubernetes_pod_name]
        target_label: instance
    basic_auth:
      username: prometheus
      password_file: /etc/prometheus/nova-password
```

To look at one by hand: `kubectl port-forward nova-0 7423`, and then `curl -u default http://127.0.0.1:7423/status`.

## When the primary is gone

First wait: if only its pod or its machine is gone, Kubernetes starts it again elsewhere with the same disk, and nothing
is lost. If its machine doesn't answer, Kubernetes doesn't move the pod by itself, because it may still run there.

**If the disk is lost, or you can't wait:**

1. Make sure that the old primary is off and stays off. Two servers that both accept writes part ways for good.

   ```bash
   kubectl scale statefulset/nova --replicas=0
   kubectl get pod nova-0        # has to say NotFound
   ```

2. Look which replica has the latest changes, by `position`:

   ```bash
   kubectl exec nova-replica-0 -- nova-cli REPLICA
   kubectl exec nova-replica-1 -- nova-cli REPLICA
   ```

3. Promote it. Writes that only the old primary had are lost.

   ```bash
   kubectl exec nova-replica-0 -- nova-cli REPLICA PROMOTE FORCE
   ```

4. Let `nova:7422` lead to it, and the other replicas follow it:

   ```bash
   kubectl patch service nova --patch \
     '{"spec": {"selector": {"statefulset.kubernetes.io/pod-name": "nova-replica-0"}}}'
   kubectl exec nova-replica-1 -- nova-cli REPLICA OF nova-replica-0.nova-pods:7422
   ```

5. Write the same into your files, or the next `kubectl apply` turns it back: the name of the pod in the Service
   `nova`, and `nova-replica-0.nova-pods:7422` as `NOVA_REPLICA_OF` in **both** StatefulSets. With Helm,
   `writeTo: nova-replica-0` does all of this. When you apply them, the pods start again one after the other, the new
   primary too, and nobody can write until it is back.

6. Start the old primary again, as a replica. Don't skip step 5: with an empty disk and without `NOVA_REPLICA_OF`, it
   would be a new primary without data, and `nova-read` would lead there too.

   - **If its disk is lost,** delete the claim with `kubectl delete pvc data-nova-0`, and apply your files. It gets a new
     disk and a copy of the data.
   - **If its disk is there,** apply your files, and then send it `REPLICA OF nova-replica-0.nova-pods:7422`. What only
     it had [goes into a file](../../docs/COMMANDS.md#following-another-primary).

The new primary keeps its name, `nova-replica-0`. Each server has its role on its disk, so a restart changes nothing.
With [encryption](#encryption), the port in `REPLICA OF` is 7425.

**To move the primary while it works,** such as before its machine is replaced, use `REPLICA PROMOTE` without `FORCE` on
a replica. No write is lost. Then do steps 4 and 5, and send the old primary `REPLICA OF` as well, so that it goes on as
a replica.

## Newer versions

Replicas come first, because an older replica may not know what a newer primary sends. Change the image of
`nova-replica`, wait for `kubectl rollout status statefulset/nova-replica`, and then change that of `nova`. With Helm,
set `image.tag` to the new version and `image.primaryTag` to the old one, and remove `primaryTag` once the replicas are
ready. This is for a primary in `nova-0`. After a promotion, move the primary back there first.

While the primary starts again, nobody can write. For a shorter gap, promote a replica first, as above.

## Encryption

The plain manifests don't encrypt anything: whoever can read on the network between the pods sees the passwords and the
data. The chart encrypts all connections, those of replicas included, with a certificate in a Secret of the type
`kubernetes.io/tls`:

```bash
helm install nova deploy/kubernetes/chart --set existingSecret=nova --set tls.secretName=nova-tls
```

Clients then use port 7425. The certificate has to be for each name that somebody connects to. With two replicas and the
release `nova`, that is `nova`, `nova-read`, `nova-0.nova-pods`, `nova-replica-0.nova-pods`, and
`nova-replica-1.nova-pods`, and the longer forms that your clients use, such as `nova.default.svc`. **Name each pod:**
replicas don't accept `*.nova-pods`, because too little follows the `*`. The key `ca.crt` has the certificate that replicas trust. If it isn't in the Secret, set
`tls.caKey` to the empty text, and they trust public issuers. Nova uses a new certificate without a restart.

## Backups

Replicas aren't a backup: a deletion reaches them too. Backups need a disk of their own, a server that knows it, and
something that starts them. [Backups](../../docs/OPERATIONS.md#backups) explains what a backup has and lacks.

> [!NOTE]
> The test that follows this guide doesn't cover backups yet. Restore one once, before you rely on them.

### Make one every night

1. Write your image and the size of the disk into [`backups.yaml`](backups.yaml), and apply it. It has the disk, and a
   job that makes a backup every night and then deletes those that are older than 7 days:

   ```bash
   kubectl apply -f deploy/kubernetes/backups.yaml
   ```

2. Give the disk to the primary. In the StatefulSet `nova`, add to `env`, `volumeMounts`, and `volumes`, and apply it,
   which starts Nova again:

   ```yaml
             env:
               - name: NOVA_BACKUP_DIR
                 value: /backups
             volumeMounts:
               - name: backups
                 mountPath: /backups
         volumes:
           - name: backups
             persistentVolumeClaim:
               claimName: nova-backups
   ```

   In the chart, `settings.backup_dir`, `extraVolumeMounts`, and `extraVolumes` do that, but for the replicas too.
   They can't share the disk with the primary on other machines, so use the chart's values only without replicas.
3. Make the first one now, and look at it:

   ```bash
   kubectl create job --from=cronjob/nova-backup nova-backup-first
   kubectl wait --for=condition=complete job/nova-backup-first --timeout=1h
   kubectl exec nova-0 -- nova-cli BACKUP STATUS
   ```

With [encryption](#encryption), the job needs `--port`, `7425`, `--tls`, and `--tls-ca` with the path of the certificate
after `nova-cli`. After a [promotion](#when-the-primary-is-gone), the new primary needs the disk instead. Let your
monitoring alert on [backups that are too old](../grafana/README.md#alerts), because nobody notices a job that fails.

### Check one

This reads every byte of a backup, and changes nothing. `last` in `BACKUP STATUS` is the name of the newest:

```bash
kubectl exec nova-0 -- nova-server check-backup /backups/2026-12-14T021500Z
```

### Restore one

**Everything that was written after the backup is as before it.** The data of now stays on the disk next to it, so the
disk of `nova-0` needs room for both.

1. Stop Nova, the replicas too if there are any:

   ```bash
   kubectl scale statefulset/nova --replicas=0
   kubectl scale statefulset/nova-replica --replicas=0   # only with replicas
   kubectl get pods -l app.kubernetes.io/name=nova       # has to say that there are none
   ```

2. Write your image and the name of the backup into [`restore.yaml`](restore.yaml), and apply it. The log says what was
   restored:

   ```bash
   kubectl apply -f deploy/kubernetes/restore.yaml
   kubectl wait --for=condition=complete job/nova-restore --timeout=1h
   kubectl logs job/nova-restore
   kubectl delete job nova-restore
   ```

3. **With replicas, delete their disks.** The restored database begins a history of its own, and they get a new copy of
   it: `kubectl delete pvc data-nova-replica-0 data-nova-replica-1`.
4. Start Nova again by applying your files, or with `helm upgrade`, and look at the data.

If something went wrong, the data of before is in `/data/nova-old`. Delete it once you don't need it anymore, or the
next restore refuses to start. The image of Nova has no shell for that, so use a pod with `busybox` and the claim
`data-nova-0`, as `restore.yaml` does.

## Removing it

`kubectl delete -f` and `helm uninstall` keep the disks. This **deletes the data**:

```bash
kubectl delete pvc -l app.kubernetes.io/name=nova
```
