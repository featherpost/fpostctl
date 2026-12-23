# fpostctl

`fpostctl` deploys and operates a Featherpost server that runs with Docker
Compose. It writes the deployment folder, starts the server, updates it to a
new version with a snapshot and an automatic rollback, and covers the daily
tasks: status, logs, restart, snapshots and restore.

It talks to Docker Compose and to GitHub (to find new versions). It needs no
database access of its own, and it never prints a secret: `SESSION_SECRET`
and every other key that looks like a secret shows as `set` or `missing`.

## Install

Download the file for your machine from the
[releases](https://github.com/featherpost/fpostctl/releases), check it against `SHA256SUMS`, and unpack it:

| Machine | File |
|---------|------|
| Linux, Intel or AMD | `fpostctl-x86_64-unknown-linux-musl.tar.gz` |
| Linux, ARM | `fpostctl-aarch64-unknown-linux-musl.tar.gz` |
| Mac, Apple silicon | `fpostctl-aarch64-apple-darwin.tar.gz` (may follow the Linux files by a while) |

```bash
sha256sum --check --ignore-missing SHA256SUMS   # on a Mac: shasum -a 256 --check --ignore-missing SHA256SUMS
tar -xzf fpostctl-x86_64-unknown-linux-musl.tar.gz
sudo install fpostctl /usr/local/bin/
fpostctl --version
```

Or build it from a checkout of the repository:

```bash
cargo install --locked --path .
```

The server needs Docker with the Compose plugin. The Linux binaries are
static, so they run on any distribution.

## Quick start

On the server:

```bash
fpostctl init
```

`init` asks how the blog is reached (`split` or `single`), the host names, the
reverse proxy (the bundled Caddy or your own), the email for Let's Encrypt and
the data folder. It writes `.env`, the Compose file and the proxy configuration
into the deployment folder, starts the server and waits until it is healthy. It then
prints the one-time link to create the first administrator. It needs a
terminal in this version, so it cannot run from a script or a pipe. If it
stops half way, run it again: it resumes.

The deployment folder holds `.env`, the Compose file, `fpostctl.toml`,
`snapshots/` and, unless you answer otherwise, `data/`. Every command works on
the first of these:

1. `--dir <PATH>`;
2. the `FPOSTCTL_DIR` environment variable (set it once in your shell's
   profile instead of passing `--dir` every time);
3. `/srv/featherpost`, when it exists or when you run as root;
4. `~/featherpost` otherwise.

When it is not `--dir`, the command prints the folder it picked. `sudo
fpostctl` runs as root, with root's home: it finds a deployment in
`/srv/featherpost`, not one in your `~/featherpost`.

### Without root

fpostctl does not need root. It needs a user that can use Docker and write
to the deployment folder:

```bash
sudo usermod -aG docker $USER          # then log out and in again
sudo mkdir /srv/featherpost && sudo chown $USER: /srv/featherpost   # or use ~/featherpost
```

The data folder belongs to the app's user inside the container (uid 65532):
fpostctl creates it, snapshots and restores it through a short-lived
container, so that needs no `sudo` either. Being in the `docker` group is
close to being root on that machine (a container can mount any folder): add
only users you trust. Rootless Docker is not tested.

### On a Mac

Docker Desktop and Colima run Docker in a VM that sees only the Mac folders it
shares; Colima shares only your home folder by default. Keep the deployment
folder in a shared one (the default `~/featherpost` is): elsewhere, such as
`/tmp` with Colima, the containers write into the VM, and a snapshot stops with
an error that says so. Colima also
cannot publish the app on the Mac's own network addresses (`config publish`);
`127.0.0.1:3000` works.

Already have Nginx, Traefik or a tunnel in front? Answer "None" to the proxy
question, and use `fpostctl init --print-proxy-config` to print the proxy
settings to copy.

Run `fpostctl` with no command on a terminal to open a menu of the daily
tasks. Without a deployment it offers `init`.

## Commands

These match `fpostctl --help`.

| Command | What it does |
|---------|--------------|
| `init` | Write the deployment folder and start the server. `--force` replaces files that exist (never `.env` values); `--print-proxy-config` prints the reverse proxy configuration and exits. |
| `config check` | Check `.env` and the Compose file. |
| `config publish [IP:PORT ...]` | Without the bundled Caddy: show, or replace, the addresses the app is published on besides `127.0.0.1:3000`; `--none` keeps `127.0.0.1:3000` only. Starts a new app container. |
| `update` | Move the server to a newer version. `--check` only looks (exit 10 when there is one); `--to <VERSION>` picks a version; `--channel stable\|rc` picks the release channel; `--image <IMAGE>` uses another image (refused while the Compose file does not read `FEATHERPOST_IMAGE`). |
| `rollback` | Go back to the version before the last update. |
| `versions` | List the versions that can be installed. |
| `status` | Show the state of the server. |
| `logs` | Show the server's logs. `-f` follows; `--errors` shows errors only; `--since <TIME>` (such as `1h`); `--caddy` shows the proxy's logs instead. |
| `start`, `stop`, `restart` | Start, stop or restart the server. `restart` starts a new container, so changes to `.env` apply. |
| `run` | Run a server command in the container, such as `fpostctl run -- create-admin`. |
| `snapshot` | Copy the data folder to a snapshot. |
| `snapshots` | List the snapshots. |
| `restore [SNAPSHOT]` | Put a snapshot, an off-site backup (`--from drive\|s3`) or an export zip (`--file <PATH>`) back. |

Options that every command takes:

| Option | What it does |
|--------|--------------|
| `--dir <PATH>` | The deployment folder (default: `$FPOSTCTL_DIR`, else `/srv/featherpost` when it exists or for root, else `~/featherpost`). |
| `--host <SSH>` | Run the command on another machine over SSH. |
| `--dry-run` | Show what would change and change nothing. |
| `--json` | Print machine-readable output. |
| `-y`, `--yes` | Answer yes to every question. |

Exit codes: `0` ok, `1` failed, `2` wrong usage, `10` `update --check` found
an update.

## A reverse proxy on another server

Without the bundled Caddy the app is published on `127.0.0.1:3000`. When your
proxy runs on another server, `init` asks for more addresses (`IP:PORT`, such
as the private address `10.0.0.5:3000`), and `fpostctl config publish` changes
them later:

```bash
fpostctl config publish 10.0.0.5:3000 10.8.0.5:3000   # replace the list
fpostctl config publish                               # show it
fpostctl config publish --none                        # 127.0.0.1:3000 only
```

fpostctl keeps the list in `fpostctl.toml` and writes it into
`docker-compose.yml` (lines ending in `# fpostctl publish`), also after each
`update`. `127.0.0.1:3000` always stays: `status` and `update` check the app
there. Every address must be a single one: `0.0.0.0` would publish the app on
the public address too.

Then:

- Allow only the proxy to reach that port. Docker writes its own iptables
  rules, so ufw does not filter ports it publishes: use the provider's firewall
  or the `DOCKER-USER` chain, for example
  `iptables -I DOCKER-USER -p tcp -d 10.0.0.5 --dport 3000 ! -s 10.0.0.2 -j DROP`.
  The app trusts the last `X-Forwarded-For` entry for its sign-in IP lock, so
  anyone else who reaches the port could get round it.
- The app reads `X-Forwarded-For` only from a private address (`10.0.0.0/8`,
  `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`). A proxy that comes from
  another address, such as Tailscale's `100.64.0.0/10`, is not trusted, and
  every reader then shares the proxy's sign-in lock.
- Traffic between the proxy and the app is plain HTTP: keep it on a private
  network, or join the servers with WireGuard on private addresses.
- `fpostctl init --print-proxy-config` prints what the proxy must do; use
  `http://10.0.0.5:3000` where it says `127.0.0.1:3000`.

## Update and rollback

`fpostctl update` does this, in order:

1. Pulls the new image while the old version keeps serving.
2. Takes a snapshot of the data and the configuration. The blog is down only
   while the database is copied; the media, pages and themes are copied while
   it runs.
3. Restarts the server on the new version.
4. Waits up to 180 s for the container to be healthy, then up to 60 s for
   `/healthz` to answer on every host.

If a wait runs out, `update` rolls back to the snapshot on its own: the old
data and the old version come back, with `.env`, the Compose file and the
Caddyfile byte for byte (your `caddy.d/` stays as it is).
If the update fails before the new version starts (writing the files, or
`docker compose up -d` itself), only the configuration goes back and the data
is left as it is.
It records the new version only once the server runs. `status` and
`versions` warn when an update did not finish. Until it is settled, `update`
refuses anything but `fpostctl update --to <that version>`, which finishes it
without a new snapshot, and `fpostctl rollback` puts back the snapshot taken
before it. If finishing fails, nothing is put back on its own: that snapshot
may be old, and putting it back loses everything written since. `update` says
which snapshot `fpostctl rollback` would put back and when it was taken.

`fpostctl rollback` does the same by hand for the last update, and waits up to
60 s for `/healthz` too. `fpostctl restore <snapshot>` puts back any snapshot
the same way: `.env`, the Compose file and the Caddyfile as they were when it
was taken, the container recreated from them, then the data; the version that
`.env` names is the one that runs. Snapshots live in `snapshots/` in the deployment
folder, named `<date>-<time>-<reason>`. The newest 5 are kept
(`keep_snapshots` in `fpostctl.toml`). Before copying, `fpostctl` checks that
the disk has room for the copy plus 1 GiB.

`fpostctl update --check` is safe in a cron job: it changes nothing and exits
`10` when a newer version exists.

## Use it over SSH

```bash
fpostctl --host me@blog.example.com status
fpostctl --host me@blog.example.com update
```

`--host` runs `fpostctl` on the server over `ssh -t`, so the server needs
`fpostctl` installed too. It warns when the two versions differ. Arguments are
quoted for a POSIX login shell on the server (sh, bash or zsh); fish and other
shells are not supported.

## What it never touches

- Values in `.env`, except `FEATHERPOST_VERSION` and `FEATHERPOST_IMAGE`.
  `rollback` and `restore <snapshot>` put back the whole `.env` saved in the
  snapshot, and say so before they start.
- `caddy.d/` (your own proxy snippets, never put back from a snapshot either)
  and `docker-compose.override.yml`.
- The data folder: it is never deleted or emptied. `restore` moves the
  current data aside into a snapshot before it puts anything back.

## Releases

`fpostctl` has its own version, apart from the server's. A tag `vX.Y.Z`
builds the binaries and the GitHub release:

1. Set `version` in `Cargo.toml`, rename the `[Unreleased]` section of the
   [changelog](CHANGELOG.md) to the version and date, and merge.
2. Create a signed tag on that commit and push it:
   `git tag -s vX.Y.Z && git push origin vX.Y.Z`.
3. The release workflow stops unless the tag matches `Cargo.toml` and every
   check passes, then builds each target on a machine of its own kind, runs
   `fpostctl --version` from each archive, and publishes the archives,
   `SHA256SUMS` and the changelog section. A tag with a dash, such as
   `v0.2.0-rc.1`, makes a pre-release. The release waits for the Linux
   builds only; the Apple silicon file and its `SHA256SUMS` line are added
   when that build is done. GitHub's macOS runners are often short: when the
   Mac job is cancelled, re-run the run's failed jobs
   (`gh run rerun <run> --failed`) to add the file later.

0.1.0-rc.1 was built in the featherpost repository; its release has been
removed. Every release since 0.1.0-rc.2 is on this repository's releases page.

## Deployment files

`deploy/` holds copies of the server's deployment files (Compose, Caddy,
`.env.example`) from the newest server release fpostctl knows. `config check`
falls back to the embedded no-proxy Compose file when it cannot download the
one for the running version, and the tests check fpostctl against all of them.
Copy them again from the server repository when a server release changes them.

## License

fpostctl is licensed under the [GNU Affero General Public License, version 3](LICENSE) (`AGPL-3.0-only`), like Featherpost. Releases up to `0.1.0-rc.3` were released under MIT OR Apache-2.0 and stay so.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in fpostctl by you is licensed under `AGPL-3.0-only`, without any additional terms or conditions.
