# Install Nova

There are two ways. **With Docker**, you need nothing else and have a password from the start. **From source**, you need
[Rust](https://rustup.rs) 1.90 or newer, and get the two programs `nova-server` and `nova-cli`.

Nova has no release yet. File formats and commands can still change, so don't keep the only copy of important data in
it.

## With Docker

```bash
git clone https://github.com/adelekecode/Nova.git
cd Nova
echo "NOVA_PASSWORD=$(openssl rand -hex 32)" > .env
docker compose up --detach --wait
docker compose exec nova nova-cli DOCTOR
```

The second to last command builds Nova, which takes a few minutes the first time. The last one says whether the server
answers and the password is right.

Programs on this computer connect to `127.0.0.1:7422` with the password from the file `.env`. Others on the network
can't connect, because connections to this port aren't encrypted. To let them, see
[on a network that you don't control](../OPERATIONS.md#on-a-network-that-you-dont-control).

| To | Use |
| --- | --- |
| Open a session | `docker compose exec nova nova-cli` |
| See the log | `docker compose logs nova` |
| Stop, and keep the data | `docker compose down` |
| Start again | `docker compose up --detach --wait` |
| Stop, and **delete the data** | `docker compose down --volumes` |

Nova also starts again by itself when Docker does, unless you stopped it.

## From source

```bash
git clone https://github.com/adelekecode/Nova.git
cd Nova
cargo install --locked --path crates/server
cargo install --locked --path crates/cli
```

This puts both programs in `~/.cargo/bin`, where your shell finds them if you installed Rust with rustup. Then start the
server. It keeps its data in the directory `nova-data`, in the directory where you start it:

```bash
nova-server
```

It says `Ready to accept connections`. Open another terminal, and check it:

```text
$ nova-cli PING
PONG
$ nova-cli WRITE 'cpu{host="web-01"}' now 42.5
OK
$ nova-cli QUERY cpu -1h now
cpu{host="web-01"}
timestamp      value
1797287338997  42.5

(1 series, 1 points)
```

Stop the server with Ctrl-C. Everything that was confirmed with `OK` is on disk, so it is there again after the next
start.

## Update

There are no releases to choose from yet, so this takes the newest state of the repository. Read the
[changelog](../../CHANGELOG.md) first. Make a copy of the data while the server is stopped, because an earlier version
may not be able to open the files of a later one. `nova-cli INFO` shows the commit that your version was built from.
Note it, so that you can go back.

### Copy the data with Docker

In the directory `Nova`, stop the server and pack everything into a file next to that directory:

```bash
docker compose down
mkdir -p ../nova-backup
docker run --rm --volume nova_data:/data:ro --volume "$PWD/../nova-backup:/copy" alpine tar -czf /copy/nova-data.tar.gz -C /data .
tar -tzf ../nova-backup/nova-data.tar.gz
```

The last command lists what is in the copy. Only go on if it has the directory `./segments/` and at least one log, a
file whose name begins with `./nova` and ends with `.wal`, such as `./nova.wal` or `./nova-00000000000000000001.wal`.
Every data directory has both from its first start. Your data is spread over all the files, so **keep the whole copy**:
no single file holds all of it. The copy isn't encrypted, so keep it where only you can read it. Then get the new
version, and start it:

```bash
git pull
docker compose up --detach --wait --build
```

### Go back to the copy with Docker

**This deletes everything that was written after the copy.** In the directory `Nova`:

```bash
tar -tzf ../nova-backup/nova-data.tar.gz
docker compose down --volumes
docker compose create
docker run --rm --volume nova_data:/data --volume "$PWD/../nova-backup:/copy:ro" alpine tar -xzf /copy/nova-data.tar.gz -C /data
docker compose up --detach --wait
```

The first command only checks that the copy can be read: look for `./segments/` and a log, as above, before you go on.
The copy takes the place of the whole data directory. To go back to the earlier version as well, run
`git checkout <commit>` and `docker compose build` before the second one.

### From source

Stop the server with Ctrl-C. Then, where `nova-data` is:

```bash
cp -a nova-data nova-data-before-update
```

In the directory `Nova`, get the new version, and start the server again as before:

```bash
git pull
cargo install --locked --path crates/server
cargo install --locked --path crates/cli
```

To go back, stop the server, install the earlier commit in the same way, and start it with
`nova-server --data-dir nova-data-before-update`.

## Remove

With Docker, `docker compose down --volumes` deletes the container **and all data**. From source, stop the server, run
`cargo uninstall nova-server nova-cli`, and delete the directory `nova-data`, **which holds all data**.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| `NOVA_PASSWORD is missing` | There is no file `.env` in this directory. Make it as above |
| `Address already in use` | Something else uses port 7422, perhaps another Nova. Stop it, or choose another port with `--listen 127.0.0.1:7433`, and with `-p 7433` for `nova-cli` |
| `already in use by another Nova instance` | Another server has the same data directory. Only one can use it |
| The data is gone after a restart from source | The server was started in another directory, and made a new `nova-data` there. Set a [fixed path](settings.md) |
| `NOAUTH` | The server has a password. [How `nova-cli` gets it](../COMMANDS.md#passwords) |

Next: [change settings](settings.md), or write your first points [from a program](../../clients/README.md).
