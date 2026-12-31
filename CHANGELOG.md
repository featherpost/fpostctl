# Changelog

All notable changes to `fpostctl` are listed here. Releases are tagged
`vX.Y.Z`. 0.1.0-rc.1 was built in the featherpost repository; its release has
been removed, so the first one to download is 0.1.0-rc.2. 0.1.0-rc.5 was
tagged but never released (its Apple silicon build found no runner): its
changes ship in 0.1.0-rc.6.

## [Unreleased]

## [0.1.0-rc.17] - 2027-01-01

### Added

- `logs --all` shows everything that is kept, not only the last 200 lines.

### Security

- A new data folder is only for the blog's own user (mode `700`). For an existing one:
  `sudo chmod 700 /srv/featherpost/data`.
- Diffs also hide secrets that are commented out, `HEARTBEAT_URL`, and a password in an address
  that holds a `/`, `?` or `#`.
- Text from elsewhere that `fpostctl` prints itself, such as release notes, can no longer
  control the terminal.
- Putting back a snapshot's files does not follow a link left in the deployment folder.

### Fixed

- `init` names the deployment folder in the language that was chosen.
- Quick refuses a folder the data cannot be in, such as one with a space, before its questions.

## [0.1.0-rc.16] - 2027-01-01

### Added

- `install.sh` installs `fpostctl` on a Linux server with one command and starts `init`:
  `curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh | sudo sh`. It
  checks the download against `SHA256SUMS`, keeps an installed version that is equal or
  newer, and speaks Vietnamese and English. `FPOSTCTL_VERSION` picks a version. Every
  release has the script too.
- `init` offers a Quick set-up, which asks only for the domain and an email address: one
  address, the bundled Caddy, data in the deployment folder. Custom asks everything else.
- `init` offers to install Docker on Linux, and to start it when it does not run. `--yes`
  does not agree to installing it.
- With the bundled Caddy, `init` shows the DNS records to create and waits until the names
  point to the machine. To find its public address it asks `api.ipify.org` when no network
  card has one.
- `init` ends with the full link that creates the first administrator, also shown before the
  last wait, and claims success only when every address of the blog answers.
- `init` looks for a blog that is already on the machine, in the usual folders and in Docker,
  and stops instead of installing over it.
- Messages and help in Vietnamese. `init` asks for the language; `fpostctl config language
  [en|vi]` shows or changes it, and `FPOSTCTL_LANG` wins over it. `--json` stays as it is.
- `fpostctl change-host` gives a running blog other host names, or moves it between one
  address (`single`) and three (`split`). It asks, or takes `--mode`, `--public-host`,
  `--admin-host` and `--pages-host`; shows what changes and what is left to do; waits until
  the new names point to the server; and puts everything back when the blog does not answer.
  Before it changes anything, it asks a new Caddy container whether it can read the
  configuration, and stops when it cannot, such as after a typo in `caddy.d`, or when Docker
  cannot run the check. `config portfolio` does the same, with the new domain.
  The bundled Caddy redirects the old addresses (302) until `--forget-redirects`. While a
  change is unfinished, `update`, `rollback`, `restore`, `config portfolio` and
  `config publish` refuse until `change-host` has put the old addresses back, and `status`
  (with `address_change_unfinished` in `--json`), `start`, `restart` and the menu say so.

  Do not go back to an older fpostctl after `change-host`: it loses `lang` and
  `old_addresses` in `fpostctl.toml` and writes a Caddyfile without redirects.

### Changed

- `rollback` and `restore <snapshot>` keep today's addresses of the blog instead of those in
  the snapshot, and the question says so when they differ.
- Yes/no questions are answered with the arrow keys and Enter.
- The commands that fpostctl shows start with `sudo` when it runs through `sudo`, and name the
  folder with `--dir` when they need it. A file that this user may not read is named, with
  the advice to use `sudo`. When the name `fpostctl` does not lead to the running program,
  such as with `sudo` on RHEL and its relatives, they show its full path.
- In Vietnamese, `status` tells since when the blog runs in Vietnamese too.

### Fixed

- A server that cannot open its own public address no longer counts as a blog that is down.
  With the bundled Caddy, `fpostctl` then asks Caddy on the machine itself, and warns that it
  did: `update`, `rollback`, `change-host` and `init` go on, and `status --json` has
  `here_only` for each host.
- `config check` tells where to get a missing `docker-compose.yml` or Caddyfile back, instead
  of naming `init`, which refuses once a blog is set up.

- `config portfolio` edits the Caddyfile that `CADDYFILE` in `.env` names, and puts the files
  back when Caddy does not keep running.
- `config check` also checks Caddy's configuration when Caddy does not run, which is what a
  typo causes; so `update` stops before it changes anything and names the line.

## [0.1.0-rc.15] - 2026-12-30

### Added

- `fpostctl config portfolio [DOMAIN|--none]` shows, sets or takes away the portfolio's own
  domain (`PORTFOLIO_HOST`), and prints the DNS record and, without the bundled Caddy, the
  proxy site to add. In single mode the domain is optional: the page is the blog's
  `/portfolio` without it. It needs Featherpost 0.4.0-rc.13 or later. `config check` reports a name the server would not start with.

## [0.1.0-rc.14] - 2026-12-24

### Added

- `fpostctl upgrade` replaces `fpostctl` itself with a newer release, after checking its
  SHA-256 and running it once; the server is not touched. `--check` only looks (exit 10
  when there is one), `--channel stable|rc` picks the channel. A build from source gets
  the `cargo install` command instead.

## [0.1.0-rc.13] - 2026-12-24

### Changed

- The `.env` template names `THEME_STORE`: `THEME_STORE=off` removes the theme
  store that Featherpost has since 0.4.0-rc.9.

## [0.1.0-rc.12] - 2026-12-23

### Added

- `snapshots --remove-aside` removes the folders a restore or rollback moved the old
  data into, after asking; `status` names them on one line and points at it.

### Fixed

- After `update --image <repository>:<tag>`, `config check` called a tag such as `edge`
  "not a version", so every later `update` stopped at the pre-flight check. A custom
  image now takes any Docker tag (a warning that it can change); the official image
  keeps the release rule.
- `versions` and `status` on a custom image said "cannot read the running version";
  they now say the image is not compared with the releases and how to go back.
- `update --image` uses an image that exists only on this machine (`docker build -t`)
  when it cannot be pulled, with a warning; the official image is always pulled.
- `config check` warns when the app is on a shared Docker network and no entry of
  `TRUSTED_PROXIES` lies on it: a proxy container there would show every reader as its
  own address.
- `update --to` an older version no longer prints that version's release notes and
  migrations, which describe the way up.
- `status` no longer shows "up …" for a container that keeps restarting.

## [0.1.0-rc.11] - 2026-12-23

### Changed

- Without the bundled Caddy, a proxy container on the shared Docker network
  reaches the app as `<folder>-app:3000` (such as `featherpost-app:3000`), not
  `featherpost:3000`: every deployment's app service has that name, so two
  deployments on one network answered to it in turn. The next `update` writes
  the name into `docker-compose.yml`. `featherpost:3000` keeps answering, so a
  proxy set up before works on; move it to the new name when a second
  deployment joins the network.
- `config publish --none` takes `--proxy`, to name the proxy container on a
  shared network while dropping the published addresses.
- With `--json`, text such as diffs and log lines goes to stderr. `update
  --dry-run`, `config publish` (also with `--dry-run`) and `init
  --print-proxy-config` print a JSON result.

### Fixed

- The proxy container question of `init` can be left empty (or answered
  `none`), as it says; Enter was refused with "Input required".
- `init` with a proxy on another server and a shared Docker network asks for
  both proxies, and trusts both, instead of reusing the remote one's address.
- `TRUSTED_PROXIES` follows the answers of `init`, also over an existing
  `.env`: starting over with the bundled Caddy no longer keeps a remote
  proxy's address, which hid every reader behind Caddy's.
- `rollback` and `restore` read the published addresses and the shared network
  back from the restored `docker-compose.yml`; before, `fpostctl.toml` kept
  the newer list, and the next `update` published it again.
- `config check` reports a bad `TRUSTED_PROXIES` entry (the app does not start
  with it), one set with the bundled Caddy, and none while the app is
  published for other servers or on a shared network.
- Waiting for the app stops when its container keeps restarting, with its
  logs, instead of after 180 s; `status` shows the container as restarting.
- `init` no longer replaces a `docker-compose.yml` or Caddyfile it did not
  write without `--force`, as its help said.
- HTTPS checks of `localhost` and `.localhost` names accept the certificate of
  Caddy's local authority, so `config check` and `update` work for a local
  test deployment.
- `config publish` and `init --print-proxy-config` on a deployment with the
  bundled Caddy say there is nothing to configure; on a shared network without
  `TRUSTED_PROXIES`, `config publish` names the network.
- On a Mac, `init` checks ports and addresses with `lsof` and `ifconfig` (no
  `ss` or `ip`), and `status` shows the memory of Docker's VM.

## [0.1.0-rc.10] - 2026-12-23

### Fixed

- `config publish --none` kept `TRUSTED_PROXIES` only for published
  addresses: on a shared Docker network it dropped it, and any container there
  could set the client address again, without a warning. It now keeps it on a
  shared network, and warns when a shared network has none.

### Removed

- The Mac (Apple silicon) download. GitHub's macOS runners often took no job,
  so the file came late or not at all: on a Mac, build from a checkout
  (`cargo install --locked --path .`). Earlier releases keep theirs.

## [0.1.0-rc.9] - 2026-12-23

### Fixed

- `init` without the bundled Caddy asks for the proxy container's address
  (`TRUSTED_PROXIES`) when the app joins a shared Docker network, also when it
  is published on this server only; before, it asked only for addresses on
  other servers, and any container on the network could set the client
  address. The answer may be left empty.
- `init` no longer offers to join the own network of another Featherpost
  deployment on the machine.
- The proxy examples list the app's addresses by where they answer: this
  server, other servers, the shared Docker network.

## [0.1.0-rc.8] - 2026-12-23

### Fixed

- `init`'s note on a shared Docker network said the app believes the client
  address every container there sends, also when `TRUSTED_PROXIES` names the
  proxy. It now says which: with `TRUSTED_PROXIES`, only that address; without,
  any container, and how to name the proxy (`config publish --proxy`).

## [0.1.0-rc.7] - 2026-12-23

### Added

- `init` asks which Docker network the containers use: their own, an existing
  bridge network, or a new one it creates (optionally with a subnet). The
  choice is kept in `fpostctl.toml` and written into `docker-compose.yml` by
  `init` and `update`. With the bundled Caddy only Caddy joins it; without, the
  app does, for a proxy container that reaches it as `featherpost:3000`.
- `TRUSTED_PROXIES`: with published addresses, `init` asks for the proxy's
  address and writes it to `.env`; `config publish --proxy <IP>` sets it later
  and `--none` empties it. Featherpost 0.4.0-rc.7 or later then believes
  `X-Forwarded-For` from that peer only, not from every private address.
- The proxy examples (`init`, `init --print-proxy-config`) use the address the
  proxy reaches: `featherpost:3000` on a shared network, else the first
  published address. They also set HSTS, redirect HTTP to HTTPS (Nginx) and
  list the HTML pages host.

### Changed

- `config publish` and `init` take private addresses only (10/8, 172.16/12,
  192.168/16, 100.64/10, fc00::/7); a public one needs `--allow-public`.

### Fixed

- README: the `DOCKER-USER` example matched `-d`, which Docker has already
  rewritten in that chain, so it blocked nothing; it now matches the original
  destination (`--ctorigdst`). It also says to encrypt the hop between the
  proxy and the app unless the private network is yours alone.

## [0.1.0-rc.6] - 2026-12-23

### Changed

- The deployment folder without `--dir`: `FPOSTCTL_DIR` when it is set, else
  `/srv/featherpost` when it exists or for root, else `~/featherpost`. A user
  without root no longer has to pass `--dir` to every command. The command
  prints the folder it picked. README covers running without root and on a Mac.
- Releases no longer wait for the Apple silicon build: they come out with the
  two Linux files, and the Mac file and its `SHA256SUMS` line are added when
  GitHub finds a macOS runner (re-run the failed jobs when it gave up).

### Fixed

- `config publish` works on an `init` that stopped half way: it saves the new
  list for `init` (and rewrites the Compose file when there is one) without
  starting anything. Before, an address the machine does not have stopped
  `init` at "start", and `config publish` refused to run until `init` finished.
- A snapshot stops with an error when its archives are not in the deployment
  folder after the helper container wrote them. Docker in a VM (Colima on a
  Mac) shares only some folders with it; outside them the snapshot was
  reported as taken but held only the configuration, and `rollback` failed. The
  check runs after the files, before the app is stopped.
- Clearer errors: `init` names the deployment folder it cannot create and how
  to pick another; "no deployment" mentions `--dir` and `FPOSTCTL_DIR`; a port
  Docker cannot publish says why (an address this machine does not have, or a
  port another program uses) and how to change it.

## [0.1.0-rc.5] - 2026-12-23

### Added

- A reverse proxy on another server: without the bundled Caddy, `init` asks
  where the proxy reaches the app and takes more addresses (`IP:PORT`, such as
  a private `10.0.0.5:3000`) besides `127.0.0.1:3000`. `fpostctl config
  publish [IP:PORT ...]` shows or replaces them later (`--none` for
  `127.0.0.1:3000` only) and starts a new app container. The list is kept in
  `fpostctl.toml` and written into `docker-compose.yml` by `init`, `update` and
  `config publish`. `0.0.0.0` and `::` are refused (they would publish the app
  on the public address too). README "A reverse proxy on another server" covers
  the firewall and which proxy addresses the app trusts.

## [0.1.0-rc.4] - 2026-12-22

### Changed

- **Licence: fpostctl is now `AGPL-3.0-only`** (was MIT OR Apache-2.0), like
  Featherpost. Releases up to 0.1.0-rc.3 keep their licence.
- `deploy/` copies the server's deployment files again: the Caddyfiles no
  longer say to raise Caddy's body limit with the upload limits in Settings,
  and `.env.example` shows `CADDYFILE=./Caddyfile.single` for single mode.

## [0.1.0-rc.3] - 2026-12-22

### Fixed

- `start` runs `docker compose up -d` for the server, so it also works when
  there is no container yet (before the first start, or after
  `docker compose down`); it used to fail with "no container to start".
- `status` shows `Container: stopped` for a container that has exited
  instead of the last health status Docker keeps for it (`unhealthy`).
- A failed GitHub request names the address it asked and, for 404 and
  403/429, the likely reason (a private repository or a version not
  published; the rate limit), instead of only `GitHub: HTTP 404`.
- The folder a restore moves the current data into is named
  `<stamp>-before-restore`, and `status` says the data was moved aside when
  a snapshot was put back: the same step serves `restore`, `rollback` and an
  update that rolls back. Folders named `-before-rollback` by earlier
  versions are still listed and never pruned.

## [0.1.0-rc.2] - 2026-12-22

### Changed

- fpostctl has moved to its own repository, `featherpost/fpostctl`, and its
  releases are now tagged `vX.Y.Z` there. The package is named `fpostctl`.
- `deploy/` is copied again from server v0.4.0-rc.5: the no-proxy Compose
  file notes that `DEPLOY_MODE=local` ignores `X-Forwarded-For`.

## 0.1.0-rc.1 - 2026-12-16

First release candidate.

### Added

- The commands `init` (guided, can resume), `config check`, `update`,
  `rollback`, `versions`, `status`, `logs`, `start`, `stop`, `restart`, `run`,
  `snapshot`, `snapshots` and `restore`.
- `fpostctl` with no command on a terminal opens a menu (update, status, logs,
  snapshot, restore, rollback, restart). Without a deployment it offers `init`.
- `--host <ssh target>` runs the command with `fpostctl` on that server over
  `ssh -t` and warns when the two versions differ.
- `update` pulls the new image while the old version keeps serving, takes a
  snapshot, then restarts. It waits up to 180 s for the container to be healthy,
  then up to 60 s for `/healthz` to answer on every host. If either fails it
  rolls back to the snapshot on its own. If it fails before the new version
  starts, only the configuration goes back. `update --check` exits 10 when a newer
  version exists.
- `rollback` puts back the snapshot of the last update and then waits up to
  60 s for `/healthz` on every host, as `update` does. `.env`, the Compose file
  and the Caddyfile come back byte for byte; `caddy.d/` is left alone.
- `restore <snapshot>` follows the same steps as `rollback` and records the
  version the restored `.env` names.
- `restart` starts a new container, so changes to `.env` apply.
- `status` and `versions` warn when an update did not finish; `update` then
  only finishes it (`--to` that version, no new snapshot), and `rollback` puts
  back the snapshot taken before it. A failed finish puts nothing back on its
  own; it names the snapshot and its time for `rollback`.
- Exit codes: `0` ok, `1` failed, `2` wrong usage, `10` `update --check` found
  an update.
- Snapshots under `snapshots/`; the newest 5 are kept. The blog is down only
  while the database is copied.
- Secrets (`SESSION_SECRET` and every key that looks like one) show as `set` or
  `missing`, never their value, also with `--json`.
- Prebuilt binaries for Linux (x86_64 and aarch64, static) and Apple silicon
  Macs, with `SHA256SUMS`.

### Limits

- `init` needs a terminal.
- `--host` quotes arguments for a POSIX login shell on the server (sh, bash or
  zsh).

[Unreleased]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.17...main
[0.1.0-rc.17]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.16...v0.1.0-rc.17
[0.1.0-rc.16]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.15...v0.1.0-rc.16
[0.1.0-rc.15]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.14...v0.1.0-rc.15
[0.1.0-rc.14]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.13...v0.1.0-rc.14
[0.1.0-rc.13]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.12...v0.1.0-rc.13
[0.1.0-rc.12]: https://github.com/featherpost/fpostctl/compare/v0.1.0-rc.11...v0.1.0-rc.12
[0.1.0-rc.11]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.11
[0.1.0-rc.10]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.10
[0.1.0-rc.9]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.9
[0.1.0-rc.8]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.8
[0.1.0-rc.7]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.7
[0.1.0-rc.6]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.6
[0.1.0-rc.5]: https://github.com/featherpost/fpostctl/tree/v0.1.0-rc.5
[0.1.0-rc.4]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.4
[0.1.0-rc.3]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.3
[0.1.0-rc.2]: https://github.com/featherpost/fpostctl/releases/tag/v0.1.0-rc.2
