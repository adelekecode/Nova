# Change settings

Nova runs without any settings. You need some once the data should be in a certain place, use less memory, or disappear
after a while. They go into a file, which you can check before the server uses it.

## 1. Write the file

Create `nova.toml`:

```toml
data_dir = "./my-data"
retention = "30d"
max_memory_bytes = "1GiB"
status_listen = "127.0.0.1:7423"
```

| Setting | What it does here |
| --- | --- |
| `data_dir` | Where the data is. On a server, use a full path such as `/var/lib/nova`, or the place depends on where you start Nova |
| `retention` | Points disappear once they are 30 days old. Leave it out to [keep everything](expiry.md) |
| `max_memory_bytes` | Memory for points and series. [Plan for twice as much](capacity.md#memory). The default is 2 GiB. On Linux, Nova takes a quarter of the memory instead if that is less. On other systems, set it yourself on a machine with less than 8 GiB |
| `status_listen` | An address that tells how the server is doing, for you and for monitoring |

[All settings](../OPERATIONS.md#configuration-file) are in the reference, with their defaults.

## 2. Check it

```text
$ nova-server check-config --config nova.toml
...
The settings are valid.
```

Before that, it says how many queries can run at once on this machine, and which limits for memory it lowered. This
doesn't start anything or change the data, and also works while a server is running. A mistake is named with its line:

```text
$ printf 'retention = "30 days"\nmax_conections = 10\n' > wrong.toml
$ nova-server check-config --config wrong.toml
Error: retention in line 1 of wrong.toml must be forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y
"max_conections" in line 2 of wrong.toml is not a setting. Did you mean max_connections?
```

## 3. Start with it

```bash
nova-server --config nova.toml
```

In another terminal, see what is in effect:

```text
$ nova-cli INFO
...
retention        30d
...
$ curl -s http://127.0.0.1:7423/status
state: ready
...
memory_bytes: 0 of 1073741824
...
```

## 4. Change something later

Change the file, check it, and restart the server: Ctrl-C or `SIGTERM`, and then the same command again. Nova reads its
settings only when it starts. Only [passwords, users, and certificates](../OPERATIONS.md#changes-without-a-restart) can
change while it runs. Confirmed points are kept, and `nova-cli` and most clients connect again by themselves.

**As a [service](../OPERATIONS.md#as-a-service),** the file is `/etc/nova/nova.toml`. Check it as the user that Nova
runs as, since that user has to be able to read every file that it names:

```sh
sudo -u nova /usr/local/bin/nova-server --config /etc/nova/nova.toml check-config
sudo systemctl restart nova-server
```

## One setting in three places

A setting can be in the file, in the environment, and in an option. **Options win over the environment, which wins over
the file.** The names follow from each other: `max_series`, `NOVA_MAX_SERIES`, and `--max-series`. So you can try
something once without changing the file:

```bash
nova-server --config nova.toml --max-memory-bytes 512MiB
```

With Docker, put variables under `environment:` in `compose.yaml`, such as `NOVA_RETENTION: 30d`, and run
`docker compose up --detach --wait`.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| A setting has no effect | The same setting is in the environment or an option, which win. `env \| grep NOVA_` shows the first |
| `has no effect, because there is no such setting` | A variable starts with `NOVA_`, but is misspelled. The warning suggests a name |
| The server refuses an address such as `0.0.0.0:7422` | Others could reach it without a password. [Set one](../OPERATIONS.md#passwords) |
| `must be ...` for a number with a unit | In the file, values with a unit need quotes: `"1GiB"` |
