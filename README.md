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
| Mac, Apple silicon | `fpostctl-aarch64-apple-darwin.tar.gz` |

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
stops half way, run it again: it resumes. The default folder is
`/srv/featherpost`; use `--dir` for another one.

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
| `--dir <PATH>` | The deployment folder (default `/srv/featherpost`). |
| `--host <SSH>` | Run the command on another machine over SSH. |
| `--dry-run` | Show what would change and change nothing. |
| `--json` | Print machine-readable output. |
| `-y`, `--yes` | Answer yes to every question. |

Exit codes: `0` ok, `1` failed, `2` wrong usage, `10` `update --check` found
an update.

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
   `v0.2.0-rc.1`, makes a pre-release.

0.1.0-rc.1 was built in the featherpost repository; its release has been
removed. Every release since 0.1.0-rc.2 is on this repository's releases page.

## More addresses and ports

`docker-compose.yml` publishes the app on `127.0.0.1:3000` (no proxy) or Caddy
on 80 and 443. To publish on more addresses or ports, for example a private
address for a reverse proxy on another server, put them in
`docker-compose.override.yml` in the deployment folder, one line each:

```yaml
services:
  featherpost:
    ports:
      - "10.0.0.5:3000:3000"
```

`docker compose` adds them to the others. fpostctl never writes or replaces
that file, keeps it in snapshots and puts it back on `rollback`. Keep
`127.0.0.1:3000`: `status` and `update` check the app there.
`deploy/docker-compose.override.example.yml` explains the firewall (ufw does
not filter ports Docker publishes) and which proxy addresses the app trusts.

## Deployment files

`deploy/` holds copies of the server's deployment files (Compose, Caddy,
`.env.example`) from the newest server release fpostctl knows. `config check`
falls back to the embedded no-proxy Compose file when it cannot download the
one for the running version, and the tests check fpostctl against all of them.
Copy them again from the server repository when a server release changes them.

## License

fpostctl is licensed under the [GNU Affero General Public License, version 3](LICENSE) (`AGPL-3.0-only`), like Featherpost. Releases up to `0.1.0-rc.3` were released under MIT OR Apache-2.0 and stay so.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in fpostctl by you is licensed under `AGPL-3.0-only`, without any additional terms or conditions.
