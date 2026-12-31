# fpostctl

`fpostctl` deploys and operates a Featherpost server that runs with Docker
Compose. It writes the deployment folder, starts the server, updates it to a
new version with a snapshot and an automatic rollback, and covers the daily
tasks: status, logs, restart, snapshots and restore.

It talks to Docker Compose and to GitHub (to find new versions). When `init` or
`change-host` checks DNS and no network card of the machine has a public IPv4
address, it asks `https://api.ipify.org` which address the internet sees. It
needs no database access of its own, and it never prints a secret: `SESSION_SECRET`
and every other key that looks like a secret shows as `set` or `missing`.

## Install

On a Linux server (x86_64 or aarch64), paste this into a terminal:

```bash
curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh | sudo sh
```

It downloads the newest release for your machine, checks it against
`SHA256SUMS`, puts `fpostctl` in `/usr/local/bin` and starts `fpostctl init`,
which asks everything else. Logged in as root? Use `| sh` instead of
`| sudo sh`: a small system may have no `sudo`. Until there is a stable release, the newest is a
pre-release. Running it again is safe: an installed version that is equal or
newer stays, and `init` does not install over a blog that is already there.

To read the script before you run it:

```bash
curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh -o install.sh
less install.sh
sudo sh install.sh
```

To install a version you choose, name it after `sudo`, which does not pass on
variables set before it:

```bash
curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh | sudo FPOSTCTL_VERSION=0.1.0-rc.17 sh
```

It does not go back to an older version: when a newer one is installed, that one
stays.

### By hand

Download the file for your machine from the
[releases](https://github.com/featherpost/fpostctl/releases), check it against `SHA256SUMS`, and unpack it:

| Machine | File |
|---------|------|
| Linux, Intel or AMD | `fpostctl-x86_64-unknown-linux-musl.tar.gz` |
| Linux, ARM | `fpostctl-aarch64-unknown-linux-musl.tar.gz` |

```bash
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf fpostctl-x86_64-unknown-linux-musl.tar.gz
sudo install fpostctl /usr/local/bin/
fpostctl --version
```

Or build it from a checkout of the repository (the way to get it on a Mac:
there is no Mac download):

```bash
cargo install --locked --path .
```

The blog runs in Docker with the Compose plugin. Docker does not have to be
there first: on Linux, `sudo fpostctl init` offers to install it. The Linux
binaries are static, so they run on any distribution.

### Upgrade fpostctl

```bash
sudo fpostctl upgrade
```

`upgrade` replaces the `fpostctl` file; `update` moves the server. It downloads
the newest release for your machine, checks it against `SHA256SUMS`, runs it
once, and only then puts it in place of the old file in one step. If anything
fails, the old file stays. It needs `tar`, and `sudo` when the file lies in a
folder of root's such as `/usr/local/bin`. It never runs on its own.

`SHA256SUMS` comes from the same GitHub release, so the check finds a damaged
download, not a release that was tampered with on GitHub.

Versions up to 0.1.0-rc.13 have no `upgrade`: install the next one by hand, as
above. A build from source is not replaced; `upgrade` prints the `cargo install`
command instead.

## Quick start

On the server:

```bash
sudo fpostctl init
```

The install command above starts it for you. (Without `sudo` when you are
logged in as root, or [without root](#without-root).) `init`:

1. asks for the language, Vietnamese or English;
2. stops when the blog is already set up on this machine: in the deployment
   folder, in the usual folders, or as a container of Docker;
3. offers to install Docker (on Linux) and to start it when it does not run.
   `--yes` does not agree to installing it;
4. asks how to install. **Quick** asks only for the domain and an email address
   for the HTTPS certificates: one address for the blog, the admin (`/admin`)
   and the HTML pages, with the bundled Caddy. **Custom** also asks for one
   address or three (`single` or `split`), your own reverse proxy, the Docker
   network and the data folder;
5. with the bundled Caddy, shows the DNS records to create and waits until the
   names point to this machine. After 2 minutes it asks whether to check
   again, go on anyway, or quit and continue later;
6. writes `.env`, the Compose file and the proxy configuration into the
   deployment folder, starts the blog and waits until it answers;
7. prints the full link that creates the first administrator. Lost it?
   `sudo fpostctl logs --all` has its path, `/admin/setup?token=...`: open the last
   one at the admin's address.

It says that the blog is set up only when every address answers. Until then
`update` stops at its check. It needs a terminal, so it cannot run from a
script. If it stops half way, run it again: it resumes.

The commands below are written without `sudo`. When you set up the blog with
`sudo`, its `.env` belongs to root, so put `sudo` before them too; the commands
that fpostctl shows have it already.

The deployment folder holds `.env`, the Compose file, `fpostctl.toml`,
`snapshots/` and, unless you answer otherwise, `data/`. Every command works on
the first of these:

1. `--dir <PATH>`;
2. the `FPOSTCTL_DIR` environment variable (set it once in your shell's
   profile instead of passing `--dir` every time);
3. `/srv/featherpost`, when it exists or when you run as root;
4. `~/featherpost` otherwise.

When it is not `--dir`, the command prints the folder it picked on a terminal
(not with `--json` or when its output goes to a pipe or a file). `sudo
fpostctl` runs as root, with root's home: it finds a deployment in
`/srv/featherpost`, not one in your `~/featherpost`.

### Language

fpostctl speaks English and Vietnamese. It takes the first of these:

1. the `FPOSTCTL_LANG` environment variable, `en` or `vi`;
2. the language saved in `fpostctl.toml`: the answer in `init`, or
   `fpostctl config language vi`;
3. the locale of the terminal (`LC_ALL`, `LC_MESSAGES`, `LANG`);
4. English.

`sudo` does not pass on variables set before it: `sudo FPOSTCTL_LANG=vi fpostctl
status`. `--json` output and what Docker, Caddy and the server write are never
translated.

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
| `init` | Write the deployment folder and start the server. `--force` replaces a `docker-compose.yml` or Caddyfile that fpostctl did not write and starts a stopped init over without asking (`.env` values are kept); `--print-proxy-config` prints the reverse proxy configuration and exits. |
| `config check` | Check `.env` and the Compose file. |
| `config publish [IP:PORT ...]` | Without the bundled Caddy: show, or replace, the addresses the app is published on besides `127.0.0.1:3000`; `--none` keeps `127.0.0.1:3000` only. Starts a new app container. |
| `config portfolio [DOMAIN]` | Show, or set, the portfolio's own domain (`PORTFOLIO_HOST` in `.env`). Split mode needs it to publish the page; in single mode the page is the blog's `/portfolio` without it. `--none` takes it away after asking. Starts a new app container, and a new Caddy when it is the bundled one, then says which DNS record and proxy settings are left to make. Needs a server that has it. |
| `config language [en\|vi]` | Show the language of the messages, or save another one. `FPOSTCTL_LANG` wins over it. |
| `change-host` | Give the blog other host names, or move it between one address and three (`--mode split\|single`, `--public-host`, `--admin-host`, `--pages-host`; it asks when none is given). `--skip-dns-check` does not wait for DNS; `--replace-caddyfile` goes on when your edits in the Caddyfile would no longer apply; `--forget-redirects` stops redirecting the old addresses. See [Change the blog's address](#change-the-blogs-address). |
| `update` | Move the server to a newer version. `--check` only looks (exit 10 when there is one); `--to <VERSION>` picks a version; `--channel stable\|rc` picks the release channel; `--image <REPOSITORY:TAG>` uses another image (refused while the Compose file does not read `FEATHERPOST_IMAGE`; an image built on this machine is used when it cannot be pulled). `versions` and `update --check` do not compare such an image with the releases; `update --to <VERSION>` goes back to an official one. |
| `upgrade` | Replace `fpostctl` itself with a newer release; the server stays as it is. `--check` only looks (exit 10 when there is one); `--channel stable\|rc` picks the release channel (default: `rc` for a pre-release, else `stable`). |
| `rollback` | Go back to the version before the last update. |
| `versions` | List the versions that can be installed. |
| `status` | Show the state of the server. |
| `logs` | Show the server's logs. `-f` follows; `--errors` shows errors only; `--since <TIME>` (such as `1h`); `--caddy` shows the proxy's logs instead; `--all` shows everything that is kept, not only the last 200 lines. |
| `start`, `stop`, `restart` | Start, stop or restart the server. `restart` starts a new container, so changes to `.env` apply. |
| `run` | Run a server command in the container, such as `fpostctl run -- create-admin`. |
| `snapshot` | Copy the data folder to a snapshot. |
| `snapshots` | List the snapshots. `--remove-aside` removes, after asking, the folders a restore moved the old data into (`<time>-before-restore`). |
| `restore [SNAPSHOT]` | Put a snapshot, an off-site backup (`--from drive\|s3`) or an export zip (`--file <PATH>`) back. |

Options that every command takes:

| Option | What it does |
|--------|--------------|
| `--dir <PATH>` | The deployment folder (default: `$FPOSTCTL_DIR`, else `/srv/featherpost` when it exists or for root, else `~/featherpost`). |
| `--host <SSH>` | Run the command on another machine over SSH. |
| `--dry-run` | Show what would change and change nothing. |
| `--json` | Print machine-readable output. |
| `-y`, `--yes` | Answer yes to every question. |

Exit codes: `0` ok, `1` failed, `2` wrong usage, `10` `update --check` or
`upgrade --check` found a newer version.

## A reverse proxy on another server

Without the bundled Caddy the app is published on `127.0.0.1:3000`. When your
proxy runs on another server, `init` asks for more addresses (`IP:PORT`, such
as the private address `10.0.0.5:3000`) and for the proxy's own address, and
`fpostctl config publish` changes them later:

```bash
fpostctl config publish 10.0.0.5:3000 --proxy 10.0.0.2   # replace the list, name the proxy
fpostctl config publish --proxy 10.0.0.3                 # another proxy, same addresses
fpostctl config publish                                  # show both
fpostctl config publish --none                           # 127.0.0.1:3000 only
```

fpostctl keeps the list in `fpostctl.toml` and writes it into
`docker-compose.yml` (lines ending in `# fpostctl publish`), also after each
`update`. `127.0.0.1:3000` always stays: `status` and `update` check the app
there. Every address must be a single private one (`10.x`, `172.16-31.x`,
`192.168.x`, `100.64-127.x`, `fd00::/8`): `0.0.0.0` would publish the app on
the public address too, and a public address only with `--allow-public` (the
app answers there in plain HTTP).

The proxy's address goes into `TRUSTED_PROXIES` in `.env` (Featherpost
0.4.0-rc.7 or later reads it; `--none` empties it, except on a shared Docker
network, where `--none --proxy <IP>` names the proxy container instead;
`config check` reports a bad entry, which stops the app at start). Only that
peer may then
set the client address with `X-Forwarded-For`, which the sign-in IP lock uses.
Without it the app believes any private address, so every other host on that
network (other customers on a provider's private network, other VPN peers)
could reach the port and pick a new client address for each sign-in attempt.
Use the address the app sees: the proxy's address on the private network, or
its Tailscale address (`100.x`). Then:

- **Allow only the proxy to reach that port.** Docker writes its own iptables
  rules, so ufw does not filter ports it publishes. Use the provider's
  firewall, or the `DOCKER-USER` chain matched on the original destination
  (Docker has rewritten `-d` to the container's address by then):

  ```bash
  iptables -I DOCKER-USER -p tcp -m conntrack --ctorigdst 10.0.0.5 \
    --ctorigdstport 3000 ! -s 10.0.0.2 -j DROP
  ```

  Rules added by hand are lost at reboot: save them with your distribution's
  tool (`iptables-persistent`, for example). Without a firewall, anyone who
  reaches the port also reaches the admin (the app picks the site by the
  `Host` header), past any rule of your proxy.
- **Encrypt the hop** unless the private network is yours alone. Between the
  proxy and the app, sign-in passwords, session cookies, set-up and invite
  links and uploads travel in plain HTTP. Join the servers with WireGuard (or
  Tailscale) and publish on that interface's address.
- `fpostctl init --print-proxy-config` prints what the proxy must do, with the
  first published address in its Caddy and Nginx examples.

## A shared Docker network

`init` also asks which Docker network the containers use: their own (the
default), an existing bridge network, or a new one it creates (with a subnet
if you give one). fpostctl writes the choice into `docker-compose.yml`
(`fpostctl-shared`, lines marked `# fpostctl network`), also after each
`update`; it never removes the network.

- With the bundled Caddy, only Caddy joins the network, so it can reach other
  containers there; the app stays on its own.
- Without, the app joins it, and a proxy container on that network reaches it
  as `<folder>-app:3000`, where `<folder>` is the deployment folder's name
  (`featherpost-app:3000` for `~/featherpost`); `init` and the proxy examples
  print it. Every deployment's app service is called `featherpost`, so on a
  network two deployments share only that name reaches the right one. Every
  container on that network can then reach the app directly, past your proxy.
  Without `TRUSTED_PROXIES` the app also believes the client address any of
  them sends. So `init` then asks for your proxy container's address on the
  network, also when it asked for a proxy on another server (both are
  trusted): give the container a fixed address there (`ipv4_address` in its
  Compose file) and enter it. Left empty (or `none`), put only containers you
  trust on the network; `fpostctl config publish --proxy <IP>` sets it later.

Only `bridge` networks are offered: on `macvlan` or `ipvlan` the app would get
an address of its own on the physical network, and `overlay` reaches other
hosts. The own network of another Featherpost deployment on the machine is
left out too.

## Change the blog's address

```bash
fpostctl change-host                                   # asks
fpostctl change-host --public-host new.example.com     # the others stay as they are
fpostctl change-host --mode split --admin-host admin.example.com --pages-host pages.example.com
```

`change-host` shows what changes and what is left for you to do, and asks before
it starts (`--dry-run` stops there). With the bundled Caddy it then waits until
the new names point to this server; `--yes` does not skip that. It writes
`.env`, `fpostctl.toml` and the Caddyfile, starts new containers, looks whether
Caddy keeps running and asks every host that points to this server for
`/healthz`. If Caddy stops or a host does not answer, the old files and
addresses come back. A host that does not point here (or is behind
Cloudflare's proxy) cannot be checked, and gives a warning. So does a host that
does not answer when you did not wait for its DNS (`--skip-dns-check`, or
"Continue anyway"). Until every host answers, `update` stops at its check. Some
servers cannot open their own public address: `fpostctl` then asks Caddy on the
machine itself, warns that it did, and goes on. The data is never touched.

- Caddy redirects the old addresses to the new ones, so keep their DNS records.
  `--forget-redirects` stops that; alone, it changes nothing else. With a proxy
  of your own, `change-host` lists the redirects to make.
- New names keep your edits in the Caddyfile. A change of mode uses the other
  Caddyfile: `change-host` shows the edits that would no longer apply and asks,
  or with `--yes` or without a terminal needs `--replace-caddyfile`. The old
  file stays in the folder, also one that `CADDYFILE` in `.env` names.
- If a run is cut off, `.change-host/` stays in the deployment folder, and
  `update`, `rollback`, `restore` and the `config` commands that write refuse.
  Run `fpostctl change-host` again: it puts the old addresses back first.
  `status`, `start`, `restart` and the menu warn about it.
- Do not go back to an older fpostctl (0.1.0-rc.15 or before) after
  `change-host`: it loses `lang` and `old_addresses` in `fpostctl.toml` and
  writes a Caddyfile without the redirects.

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
Caddyfile from the snapshot, your edits included. The bundled Caddy's file also
gets the redirects from the blog's old addresses, if there are any. Your
`caddy.d/` stays as it is.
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
`.env` names is the one that runs. Both keep today's addresses: after
`change-host`, the host names in `.env`, `CADDYFILE` and the redirects stay as
they are now, and the question before the start says so. Snapshots live in `snapshots/` in the deployment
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
`fpostctl` installed too. It warns when the two versions differ; run
`sudo fpostctl upgrade` on the older side. Arguments are
quoted for a POSIX login shell on the server (sh, bash or zsh); fish and other
shells are not supported.

## What it never touches

- Values in `.env`, except `FEATHERPOST_VERSION` and `FEATHERPOST_IMAGE`, and
  what `change-host` and `config` are asked to change.
  `rollback` and `restore <snapshot>` put back the `.env` saved in the
  snapshot, except the blog's addresses, which stay as they are today.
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
   `install.sh`, `SHA256SUMS` and the changelog section. A tag with a dash, such as
   `v0.2.0-rc.1`, makes a pre-release. Only the two Linux targets are built.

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
