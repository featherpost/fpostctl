#!/bin/sh
# Tests of install.sh, against a made-up release served from file:// addresses.
#
# Run as root in a throwaway Debian or Ubuntu container that has curl:
#   docker run --rm -v "$PWD:/repo:ro" debian:12 sh -c \
#     'apt-get update -qq && apt-get install -qq -y curl && sh /repo/tests/install.sh'
set -eu

script=$(cd "$(dirname "$0")/.." && pwd)/install.sh
[ "$(id -u)" = 0 ] || { echo "run this as root, in a container" >&2; exit 1; }
[ -r "$script" ] || { echo "no install.sh" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
chmod 755 "$work"
bin=$work/bin
site=$work/site
stubs=$work/stubs
out=$work/out
failed=0
name=

# --- the made-up release ---

# program VERSION FILE: a stand-in for fpostctl that shows how it was called.
program() {
  cat >"$2" <<PROGRAM
#!/bin/sh
case \$1 in
  --version) echo "fpostctl $1" ;;
  init)
    [ -t 0 ] && input=terminal || input=other
    echo "init of $1, input \$input, umask \$(umask), user \${SUDO_USER:-none}"
    # Ctrl-C reaches the installer too.
    [ "\${FAKE_EXIT:-}" != INT ] || kill -INT "\$PPID" "\$\$"
    exit "\${FAKE_EXIT:-0}" ;;
esac
PROGRAM
  chmod 755 "$2"
}

# release VERSION [SAYS]: its two archives and SHA256SUMS; the program says it is SAYS.
release() {
  dir=$site/v$1
  mkdir -p "$dir"
  program "${2:-$1}" "$dir/fpostctl"
  for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    tar -C "$dir" -czf "$dir/fpostctl-$target.tar.gz" fpostctl
  done
  rm "$dir/fpostctl"
  (cd "$dir" && sha256sum fpostctl-*.tar.gz >SHA256SUMS)
}

# api TAG...: the answer of GitHub's list of releases.
api() {
  {
    echo '['
    for tag; do
      printf '  {\n    "tag_name": "%s",\n' "$tag"
      printf '    "body": "Not a tag: \\"tag_name\\": \\"v99.0.0\\""\n  },\n'
    done
    echo ']'
  } >"$site/releases"
}

# --- running and checking ---

# start NAME: a new case, with an empty folder for programs and three releases.
start() {
  name=$1
  unset SUDO_USER
  rm -rf "$bin" "$site" "$stubs"
  mkdir -p "$bin" "$site" "$stubs"
  release 0.1.0-rc.9
  release 0.1.0-rc.15
  api v0.1.0-rc.9 v0.1.0-rc.15
}

# stub NAME: a program found before the real one; its text comes from standard input.
stub() {
  { echo '#!/bin/sh'; cat; } >"$stubs/$1"
  chmod 755 "$stubs/$1"
}

# with_env COMMAND...: the addresses of the made-up release, and the stubs.
with_env() {
  env PATH="$stubs:$bin:$PATH" FPOSTCTL_API="file://$site/releases" \
    FPOSTCTL_DOWNLOAD="file://$site" FPOSTCTL_BIN_DIR="$bin" "$@"
}

# no_tty [VAR=VALUE...]: run install.sh without a terminal; sets `code`.
no_tty() {
  code=0
  with_env "$@" setsid -w sh "$script" >"$out" 2>&1 </dev/null || code=$?
}

# on_tty [VAR=VALUE...]: run it through a pipe on a terminal, as in `curl ... | sudo sh`.
on_tty() {
  code=0
  with_env "$@" script -qec "cat '$script' | sh" /dev/null >"$out" 2>&1 </dev/null || code=$?
}

problem() {
  failed=$((failed + 1))
  echo "FAIL: $name: $1"
  sed 's/^/    | /' "$out"
}

exits() { [ "$code" = "$1" ] || problem "exit code $code, not $1"; }
says() { grep -qF -- "$1" "$out" || problem "does not say: $1"; }
silent_on() { ! grep -qF -- "$1" "$out" || problem "says: $1"; }

# holds [VERSION]: the folder has this version and nothing else, or nothing at all.
holds() {
  left=$(ls -A "$bin")
  if [ -z "${1:-}" ]; then
    [ -z "$left" ] || problem "left behind: $left"
  else
    [ "$left" = fpostctl ] || problem "the folder holds: $left"
    [ "$("$bin/fpostctl" --version)" = "fpostctl $1" ] || problem "not version $1"
  fi
}

# Every line is `Tiếng Việt / English`, apart from what fpostctl itself says.
bilingual() {
  if grep -v '^init of ' "$out" | grep -qv ' / '; then problem "a line in one language"; fi
}

# --- installing ---

start "installs the newest version and calls init"
on_tty SUDO_USER=lan
exits 0
says "init of 0.1.0-rc.15, input terminal, umask 0022, user lan"
holds 0.1.0-rc.15
bilingual
[ "$(stat -c '%u:%g %a' "$bin/fpostctl")" = "0:0 755" ] || problem "wrong owner or mode"

start "a stable version comes before a newer pre-release"
release 0.1.0
release 0.2.0-rc.1
api v0.2.0-rc.1 v0.1.0-rc.15 v0.1.0 v0.1.0-rc.9
on_tty
exits 0
holds 0.1.0

start "the newest of several stable versions"
release 0.9.0
release 0.10.0
api v0.9.0 v0.10.0
on_tty
exits 0
holds 0.10.0

for pinned in 0.1.0-rc.9 v0.1.0-rc.9; do
  start "installs the version asked for: $pinned"
  on_tty FPOSTCTL_VERSION="$pinned"
  exits 0
  holds 0.1.0-rc.9
done

start "replaces an older version"
program 0.1.0-rc.9 "$bin/fpostctl"
on_tty
exits 0
holds 0.1.0-rc.15

start "replaces a program that does not run"
echo broken >"$bin/fpostctl"
on_tty
exits 0
holds 0.1.0-rc.15

for kept in 0.1.0-rc.15 0.1.0 0.2.0-rc.1; do
  start "keeps version $kept, equal or newer"
  program "$kept" "$bin/fpostctl"
  rm -r "$site/v0.1.0-rc.15"
  on_tty
  exits 0
  says "init of $kept, input terminal"
  holds "$kept"
  bilingual
done

start "says why an older version asked for is not installed"
program 0.1.0-rc.15 "$bin/fpostctl"
on_tty FPOSTCTL_VERSION=0.1.0-rc.9
exits 0
says "newer than 0.1.0-rc.9"
holds 0.1.0-rc.15
bilingual

start "passes on the exit code of init"
on_tty FAKE_EXIT=7 SUDO_USER=lan
exits 7
says "sudo fpostctl init"
holds 0.1.0-rc.15
bilingual

# A root login may have no sudo at all.
start "a root login sees no sudo"
on_tty FAKE_EXIT=7
exits 7
says "hãy chạy: fpostctl init"
says "run: fpostctl init"
silent_on "sudo"
no_tty
exits 1
says "chạy: fpostctl init"
says "in a terminal: fpostctl init"
silent_on "sudo"
bilingual

start "init says itself what to do after exit code 2"
on_tty FAKE_EXIT=2
exits 2
says "init of 0.1.0-rc.15"
silent_on "fpostctl init"
holds 0.1.0-rc.15

start "Ctrl-C while init runs"
on_tty FAKE_EXIT=INT SUDO_USER=lan
exits 130
says "sudo fpostctl init"
holds 0.1.0-rc.15

start "names the full path when the folder is not searched"
on_tty FAKE_EXIT=1 PATH="$PATH" SUDO_USER=lan
exits 1
says "sudo $bin/fpostctl init"

start "without a terminal it installs and names the command"
no_tty SUDO_USER=lan
exits 1
says "sudo fpostctl init"
silent_on "init of"
holds 0.1.0-rc.15
bilingual

# --- refusing ---

# refuses TEXT: the last run failed with TEXT, and the old version is still there.
refuses() {
  exits 1
  says "$1"
  silent_on "init of"
  holds 0.1.0-rc.9
  bilingual
}

start "a wrong checksum"
program 0.1.0-rc.9 "$bin/fpostctl"
sed -i 's/^......../00000000/' "$site/v0.1.0-rc.15/SHA256SUMS"
on_tty
refuses "SHA256SUMS"

start "an archive that SHA256SUMS does not list"
program 0.1.0-rc.9 "$bin/fpostctl"
(cd "$site/v0.1.0-rc.15" && echo x >other && sha256sum other >SHA256SUMS)
on_tty
refuses "SHA256SUMS"

start "a program that is another version"
program 0.1.0-rc.9 "$bin/fpostctl"
release 0.1.0-rc.15 0.1.0-rc.14
on_tty
refuses "0.1.0-rc.15"

start "a version that does not exist"
program 0.1.0-rc.9 "$bin/fpostctl"
on_tty FPOSTCTL_VERSION=0.3.0
refuses "v0.3.0"

two_lines='0.1.0
0.1.0'
for bad in ../../x 0.1 '0.1.0;id' '0.1.0-rc 1' 0.1.0- 0.1.0-rc/1 vv0.1.0 "$two_lines"; do
  start "not a version: $bad"
  program 0.1.0-rc.9 "$bin/fpostctl"
  on_tty FPOSTCTL_VERSION="$bad"
  refuses "FPOSTCTL_VERSION"
done

start "tags that are not versions are passed over"
api 'v9.0.0/../../x' "v9.0.0\$(id)" nightly v0.1.0-rc.9
on_tty
exits 0
holds 0.1.0-rc.9

start "an answer without a version"
program 0.1.0-rc.9 "$bin/fpostctl"
api nightly
on_tty
refuses "GitHub"

for var in FPOSTCTL_API FPOSTCTL_DOWNLOAD; do
  start "an http:// address in $var"
  program 0.1.0-rc.9 "$bin/fpostctl"
  on_tty "$var=http://127.0.0.1:9/x"
  refuses "https://"
done

for status in 403 429; do
  start "GitHub's rate limit ($status)"
  program 0.1.0-rc.9 "$bin/fpostctl"
  stub curl <<STUB
printf $status
exit 22
STUB
  on_tty
  refuses "GitHub"
  says "FPOSTCTL_VERSION"
done

start "Ctrl-C while downloading leaves nothing behind"
stub curl <<'STUB'
kill -INT 0
STUB
no_tty
exits 130
holds

start "not root"
chmod 777 "$bin"
cp "$script" "$work/copy.sh"
chmod 644 "$work/copy.sh"
code=0
with_env setpriv --reuid=65534 --regid=65534 --clear-groups sh "$work/copy.sh" >"$out" 2>&1 || code=$?
exits 1
says "install.sh | sudo sh"
says "root: "
says "install.sh | sh"
holds
bilingual

# From here on a call of curl is an error.
no_download() {
  stub curl <<STUB
touch "$work/called"
exit 1
STUB
}

for machine in "Linux riscv64" "Linux armv7l" "Darwin arm64" "FreeBSD x86_64"; do
  start "another machine: $machine"
  no_download
  stub uname <<STUB
case \$1 in -s) echo ${machine% *} ;; -m) echo ${machine#* } ;; esac
STUB
  on_tty
  exits 1
  says "$machine"
  holds
  bilingual
done
[ ! -e "$work/called" ] || problem "downloads before it looks at the machine"

start "arm64 is another name of aarch64"
[ "$(uname -m)" != x86_64 ] || release 0.1.0-rc.15
stub uname <<'STUB'
case $1 in -s) echo Linux ;; -m) echo arm64 ;; esac
STUB
on_tty
exits 0
holds 0.1.0-rc.15

start "a sha256sum that knows only short options, as in BusyBox"
real=$(command -v sha256sum)
stub sha256sum <<STUB
case \$1 in --*) exit 1 ;; esac
exec $real "\$@"
STUB
on_tty
exits 0
holds 0.1.0-rc.15

start "a sort that puts 0.1.0 before its pre-releases, as in BusyBox"
no_download
rm -f "$work/called"
stub sort <<'STUB'
exec cat
STUB
on_tty
exits 1
says "coreutils"
[ ! -e "$work/called" ] || problem "downloads before it looks at sort"
holds
bilingual

start "a missing program"
for tool in id uname cat tar gzip sha256sum mktemp sort tail grep sed chmod chown mv rm mkdir; do
  ln -s "$(command -v "$tool")" "$stubs/$tool"
done
sh=$(command -v sh)
code=0
env PATH="$stubs" FPOSTCTL_BIN_DIR="$bin" "$sh" "$script" >"$out" 2>&1 || code=$?
exits 1
says ": apt-get update && apt-get install -y curl"
says "Fedora: dnf install"
says "Alpine"
silent_on "gzip"
silent_on "sudo"
holds
bilingual
code=0
env PATH="$stubs" FPOSTCTL_BIN_DIR="$bin" SUDO_USER=lan "$sh" "$script" >"$out" 2>&1 || code=$?
exits 1
says "sudo apt-get update && sudo apt-get install -y curl"
says "Fedora: sudo dnf install"
says "Alpine: sudo apk add"
bilingual

# --- a download of the script that stops half way ---

start "the script cut at half its length runs nothing"
size=$(wc -c <"$script")
head -c $((size / 2)) "$script" >"$work/cut.sh"
code=0
with_env setsid -w sh "$work/cut.sh" >"$out" 2>&1 </dev/null || code=$?
holds

start "the script cut after any line runs nothing"
no_download
rm -f "$work/called"
lines=$(wc -l <"$script")
n=1
while [ "$n" -lt "$lines" ]; do
  head -n "$n" "$script" >"$work/cut.sh"
  with_env setsid -w sh "$work/cut.sh" >"$out" 2>&1 </dev/null || :
  if [ -e "$work/called" ] || grep -q ' / ' "$out"; then
    problem "runs when cut after line $n"
    break
  fi
  n=$((n + 1))
done
holds

[ "$failed" = 0 ] || { echo "$failed failed"; exit 1; }
echo "install.sh: all tests pass"
