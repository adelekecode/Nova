# Move Nova to another machine

All data is in one directory, so moving Nova means stopping it, copying that directory, and starting it at the new
place. Clients can't write or read meanwhile. How long that takes depends on the size of the directory and on the
network between the machines: `du -sh /var/lib/nova` shows the size.

## Before you start

- **Install the same version** on the new machine, or a later one. `nova-server --version` shows it on both. An earlier
  one may not be able to open the files.
- Check that the new disk has room for the data, and for [what Nova needs on top](capacity.md#disk).
- **Copy what isn't in the data directory:** the settings, and the files that they name, such as passwords, users, the
  certificate, and its key. A certificate is for a name or an address. If the new machine has another one, you need [a
  new certificate](network.md#2-make-a-certificate).
- Make a [backup](backups.md), and keep it until everything works.

To practice, start a server with a new directory, and write something:

```bash
nova-server --data-dir ./old
```

```text
$ nova-cli BATCH 'cpu{host="web-01"}' 1700000000000 42 'cpu{host="web-01"}' 1700000060000 43
OK
```

## 1. Note how much there is

Let the programs that write stop first. Then count, so that you can compare it later:

```text
$ nova-cli QUERY cpu 0 now COUNT COMBINED
cpu
timestamp  value
0          2

(1 series, 1 points)
```

`nova-cli INFO` shows the points and series of the whole database. `points` can count one twice that was written twice,
until its files are merged, so it isn't as exact.

## 2. Stop it, and copy the directory

Stop it with Ctrl-C, or as below if it is a service. **Only copy while Nova is stopped.** It replaces files while it
runs, so a copy could miss points, or not open at all. Between directories of one machine:

```bash
cp -a ./old ./new
```

Between two machines, with Nova as a [service](../OPERATIONS.md#as-a-service) on both. The new one mustn't have started
with data of its own that you want to keep, because this replaces it:

```sh
# On the old machine. It stays off, also after a restart of the machine.
sudo systemctl disable --now nova-server
# On the new machine
sudo systemctl stop nova-server
sudo rsync -a --delete root@old.example:/var/lib/nova/ /var/lib/nova/
sudo chown -R nova:nova /var/lib/nova
sudo systemctl start nova-server
```

`rsync` needs a login on the old machine that may read the directory. If there is none, a [backup](backups.md) does the
same: make one after the programs stopped writing, copy its directory in any way, and [restore
it](../OPERATIONS.md#restoring-a-backup) on the new machine.

**With Docker,** the data is in a volume. Install Nova on the new machine, and stop both. On the old one, [pack the
volume into a file](installing.md#copy-the-data-with-docker), without the update at the end. Bring that file to the same
place on the new machine, next to the directory `Nova`, and [unpack it
there](installing.md#go-back-to-the-copy-with-docker). Clients also need the old password: it is in the file `.env`,
which git doesn't have.

## 3. Start it at the new place, and compare

```bash
nova-server --data-dir ./new
```

```text
$ nova-cli QUERY cpu 0 now COUNT COMBINED
cpu
timestamp  value
0          2

(1 series, 1 points)
$ nova-cli WRITE 'cpu{host="web-01"}' 1700000120000 44
OK
```

`nova-cli DOCTOR` also tells whether something is wrong with the server.

## 4. Send the clients there

Change the address in the programs, or the entry in the DNS if they use a name. A client that still knows the old
address gets an error, and loses nothing if it sends its points again. **Never start the old server again** once the new
one has taken writes: both would accept some, and nothing puts them together. Rename its directory, and delete it after
a few days.

## Without a long pause

A [replica](replica.md) on the new machine copies the data while the old server goes on working. Then you hand over,
which takes seconds. But **replication isn't ready to be relied on yet**, so only do that with a backup.
