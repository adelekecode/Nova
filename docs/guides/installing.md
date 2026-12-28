# Install Nova

There are three ways. **With Docker**, you need nothing else and have a password from the start. **From a release**, you
get the two programs `nova-server` and `nova-cli` ready to run, and on Linux a script that installs Nova as a service.
**From source**, you need [Rust](https://rustup.rs) 1.90 or newer and a C compiler, on Linux also `make`, and get the
same two programs.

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
can't connect, because connections to this port aren't encrypted, and anyone in between could read the password and the
data. Nova can also accept encrypted connections on an address of their own. To let others connect that way, see
[on a network that you don't control](../OPERATIONS.md#on-a-network-that-you-dont-control).

| To | Use |
| --- | --- |
| Open a session | `docker compose exec nova nova-cli` |
| See the log | `docker compose logs nova` |
| Stop, and keep the data | `docker compose down` |
| Start again | `docker compose up --detach --wait` |
| Stop, and **delete the data** | `docker compose down --volumes` |

Nova also starts again by itself when Docker does, unless you stopped it.

## From a release

**There is no release yet.** This is how it works once there is one. Each release has packages on its [GitHub
page](https://github.com/adelekecode/Nova/releases) for Linux and macOS, each for `amd64` and `arm64`. On Linux they
need glibc 2.31 or newer, as in Debian 11 and Ubuntu 20.04. Get the package for your machine and the file `SHA256SUMS`,
check the package, and unpack it. With the version and platform that you want:

```bash
version=0.1.0 platform=linux-amd64
curl -fLO "https://github.com/adelekecode/Nova/releases/download/v$version/nova-$version-$platform.tar.gz"
curl -fLO "https://github.com/adelekecode/Nova/releases/download/v$version/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf "nova-$version-$platform.tar.gz"
cd "nova-$version-$platform"
```

On macOS, check it with `shasum -a 256 --check --ignore-missing SHA256SUMS` instead. The last line of the check has to
say `OK`. The directory has `nova-server`, `nova-cli`, the changelog, and the licenses. Start the server with
`./nova-server`, and go on as [from source](#from-source) below.

**On Linux with systemd**, the package also has `install.sh` and the unit `nova-server.service`. The script installs
Nova as a service that starts with the machine, keeps its data in `/var/lib/nova`, and listens on `127.0.0.1:7422`:

```bash
sudo ./install.sh ./nova-server ./nova-cli
nova-cli PING
```

[As a service](../OPERATIONS.md#as-a-service) explains what it does, where the settings are, and how to remove it.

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

[Upgrade, and go back](upgrades.md) explains what can change in the files, and uses a [backup](backups.md), which works
while the server runs. Here are the steps for each way of installing, with a copy of the whole directory.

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

The last command lists what is in the copy. Only go on if it has the directory `./segments/` and the newest log: the
file `./nova-` followed by the highest number and `.wal`, such as `./nova-00000000000000000005.wal`, or `./nova.wal`
if no such file is there. Once there are numbered logs, `./nova.wal` only marks that its contents have moved. Every
data directory has both from its first start. Your data is spread over all the files, so **keep the whole copy**:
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

The first command only checks that the copy can be read: look for `./segments/` and the newest log, as above,
before you go on. The copy takes the place of the whole data directory. To go back to the earlier version as well, run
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

### From a release, as a service

Stop Nova, and copy the data directory:

```bash
sudo systemctl stop nova-server
sudo cp -a /var/lib/nova /var/lib/nova-before-update
```

Then get and check the new package as [above](#from-a-release), and run its `install.sh` in the same way. It puts the
new programs in place and starts Nova again. Your settings in `/etc/nova/nova.toml` stay as they are.

To go back, put the copy in the place of the data directory, and then run the `install.sh` of the earlier package in
its directory. **This deletes everything that was written after the copy:**

```bash
sudo systemctl stop nova-server
sudo rm -r /var/lib/nova
sudo cp -a /var/lib/nova-before-update /var/lib/nova
sudo ./install.sh ./nova-server ./nova-cli
```

## Remove

With Docker, `docker compose down --volumes` deletes the container **and all data**. From source, stop the server, run
`cargo uninstall nova-server nova-cli`, and delete the directory `nova-data`, **which holds all data**. As a service, see
[the end of that section](../OPERATIONS.md#as-a-service).

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| `NOVA_PASSWORD is missing` | There is no file `.env` in this directory. Make it as above |
| `Address already in use` | Something else uses port 7422, perhaps another Nova. Stop it, or choose another port with `--listen 127.0.0.1:7433`, and with `-p 7433` for `nova-cli` |
| `already in use by another Nova instance` | Another server has the same data directory. Only one can use it |
| The data is gone after a restart from source | The server was started in another directory, and made a new `nova-data` there. Set a [fixed path](settings.md) |
| Another program can't connect | [What each message means](not-connecting.md) |
| `NOAUTH` | The server has a password. [How `nova-cli` gets it](../COMMANDS.md#passwords) |

Next: [change settings](settings.md), or write your first points [from a program](../../clients/README.md).
