#!/bin/sh
# Installs fpostctl on a Linux server, then starts `fpostctl init`, which sets up the blog:
#
#   curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh | sudo sh
#
# Logged in as root, end it with `| sh`: a small system may have no sudo.
#
# It downloads the newest release from GitHub, checks it against SHA256SUMS, and puts it in
# /usr/local/bin. It changes nothing else: `init` asks before it does anything.
#
# FPOSTCTL_VERSION=0.1.0-rc.16 picks a version. FPOSTCTL_API, FPOSTCTL_DOWNLOAD and
# FPOSTCTL_BIN_DIR are for tests/install.sh.
#
# The file holds only functions until its last line, so a download that stops half way runs
# nothing.
set -eu

# Every message is in both languages: say "Tiếng Việt" "English".
say() {
  printf '%s / %s\n' "$1" "$2"
}

fail() {
  say "$1" "$2" >&2
  exit 1
}

# Whether $1 is a version such as 0.1.0 or 0.1.0-rc.16, on one line. Versions become part of
# addresses and paths, so nothing else gets through.
is_version() {
  case $1 in
    *"
"*) return 1 ;;
  esac
  printf '%s\n' "$1" |
    LC_ALL=C grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$'
}

# The newest of the versions on standard input. `sort -V` puts `~` before the end of the
# line, so 0.1.0-rc.16 comes before 0.1.0.
newest() {
  sed 's/-/~/' | LC_ALL=C sort -V | tail -n 1 | sed 's/~/-/'
}

need_programs() {
  missing=
  packages=
  for pair in curl:curl tar:tar gzip:gzip grep:grep sed:sed sha256sum:coreutils \
    mktemp:coreutils sort:coreutils; do
    command -v "${pair%%:*}" >/dev/null 2>&1 && continue
    missing="$missing ${pair%%:*}"
    case " $packages " in
      *" ${pair#*:} "*) ;;
      *) packages="$packages ${pair#*:}" ;;
    esac
  done
  # BusyBox (Alpine) has a sort of its own, which takes 0.1.0 for older than 0.1.0-rc.9.
  if [ -z "$missing" ] && [ "$(printf '0.1.0\n0.1.0-rc.9\n' | newest 2>/dev/null)" != 0.1.0 ]; then
    missing=" coreutils"
    packages=" coreutils"
  fi
  apt="${sudo}apt-get update && ${sudo}apt-get install -y$packages"
  others="Fedora: ${sudo}dnf install -y$packages; Alpine: ${sudo}apk add$packages"
  [ -z "$missing" ] || fail \
    "Máy còn thiếu:$missing. Hãy cài rồi thử lại. Debian, Ubuntu: $apt; $others" \
    "Missing here:$missing. Install it, then try again. Debian, Ubuntu: $apt; $others"
}

# fetch ADDRESS FILE: only https://, also after a redirect; file:// is for the tests. Leaves
# the HTTP status in $work/status and what curl said in $work/error.
fetch() {
  case $1 in
    https://*) proto='=https' ;;
    file://*) proto='=file' ;;
    *) fail "Địa chỉ phải bắt đầu bằng https://: $1" "The address must start with https://: $1" ;;
  esac
  curl --proto "$proto" --proto-redir '=https' --tlsv1.2 -fsSL \
    --retry 3 --retry-max-time 60 --connect-timeout 15 --max-time 600 \
    -o "$2" -w '%{http_code}' "$1" >"$work/status" 2>"$work/error"
}

# download_failed WHAT: end after a failed fetch, with curl's own reason.
download_failed() {
  why=$(sed -n '$p' "$work/error")
  fail "Không tải được $1" "Cannot download $1${why:+ ($why)}"
}

# Set `version` to the newest stable release, or without one to the newest pre-release.
find_version() {
  if ! fetch "$api?per_page=100" "$work/releases"; then
    case $(cat "$work/status") in
      403 | 429) fail \
        "GitHub đang giới hạn số lần tải từ địa chỉ mạng này. Hãy thử lại sau một giờ, hoặc chọn sẵn phiên bản bằng FPOSTCTL_VERSION" \
        "GitHub limits how often this network address may ask. Try again in an hour, or name a version with FPOSTCTL_VERSION" ;;
      *) download_failed "$api" ;;
    esac
  fi
  # In the text of a release a quote is written \", so only real tags match.
  grep -Eo '"tag_name": *"v[^"]*"' "$work/releases" | sed 's/.*"v//; s/"$//' >"$work/tags" || :
  : >"$work/stable"
  : >"$work/pre"
  while IFS= read -r tag; do
    is_version "$tag" || continue
    case $tag in
      *-*) printf '%s\n' "$tag" >>"$work/pre" ;;
      *) printf '%s\n' "$tag" >>"$work/stable" ;;
    esac
  done <"$work/tags"
  version=$(newest <"$work/stable")
  [ -n "$version" ] || version=$(newest <"$work/pre")
  [ -n "$version" ] || fail \
    "Không tìm thấy phiên bản nào trên GitHub" "Found no version on GitHub"
}

# Download, check and try `version`, then put it in place in one step.
install_version() {
  file=fpostctl-$target.tar.gz
  from=$download/v$version
  say "Đang tải fpostctl $version" "Downloading fpostctl $version"
  fetch "$from/SHA256SUMS" "$work/SHA256SUMS" || download_failed "$from/SHA256SUMS"
  fetch "$from/$file" "$work/$file" || download_failed "$from/$file"

  # Only our line, so that the check is about this file and no other.
  grep -E "^[0-9a-f]{64} [ *]fpostctl-${target}[.]tar[.]gz\$" "$work/SHA256SUMS" >"$work/sum" ||
    fail "Trong SHA256SUMS không có $file, nên chưa cài gì" \
      "SHA256SUMS does not list $file, so nothing was installed"
  (cd "$work" && sha256sum -c sum) >/dev/null 2>&1 ||
    fail "Tệp tải về không khớp SHA256SUMS, nên chưa cài gì. Hãy thử lại" \
      "The download does not match SHA256SUMS, so nothing was installed. Try again"

  # `-o`: the file belongs to root, not to the user id of the build machine.
  if ! tar -xzof "$work/$file" -C "$work" fpostctl 2>/dev/null ||
    [ ! -f "$work/fpostctl" ] || [ -L "$work/fpostctl" ]; then
    fail "Không giải nén được $file" "Cannot unpack $file"
  fi
  chown 0:0 "$work/fpostctl"
  chmod 0755 "$work/fpostctl"
  [ "$("$work/fpostctl" --version 2>/dev/null </dev/null)" = "fpostctl $version" ] ||
    fail "fpostctl $version không chạy được trên máy này, nên chưa cài gì" \
      "fpostctl $version does not run on this machine, so nothing was installed"
  mv -f "$work/fpostctl" "$bin/fpostctl" 2>/dev/null ||
    fail "Không ghi được vào $bin" "Cannot write to $bin"
  say "Đã cài fpostctl $version" "Installed fpostctl $version"
}

main() {
  api=${FPOSTCTL_API:-https://api.github.com/repos/featherpost/fpostctl/releases}
  download=${FPOSTCTL_DOWNLOAD:-https://github.com/featherpost/fpostctl/releases/download}
  bin=${FPOSTCTL_BIN_DIR:-/usr/local/bin}

  get="curl -fsSL https://github.com/featherpost/fpostctl/raw/main/install.sh"
  [ "$(id -u)" = 0 ] || fail \
    "Cần quyền root, hãy chạy: $get | sudo sh (nếu đăng nhập bằng root: $get | sh)" \
    "This needs root, run: $get | sudo sh (when logged in as root: $get | sh)"
  # For the commands in messages: a root login may have no sudo at all.
  sudo=${SUDO_USER:+sudo }
  machine="$(uname -s) $(uname -m)"
  case $machine in
    "Linux x86_64") target=x86_64-unknown-linux-musl ;;
    "Linux aarch64" | "Linux arm64") target=aarch64-unknown-linux-musl ;;
    *) fail "Chỉ chạy được trên Linux x86_64 hoặc aarch64, máy này là $machine" \
      "Only Linux on x86_64 or aarch64 is supported, this is $machine" ;;
  esac
  need_programs

  version=${FPOSTCTL_VERSION:-}
  version=${version#v}
  [ -z "$version" ] || is_version "$version" || fail \
    "FPOSTCTL_VERSION không đúng, hãy viết như 0.1.0 hoặc 0.1.0-rc.16" \
    "FPOSTCTL_VERSION is not a version, write it like 0.1.0 or 0.1.0-rc.16"

  # Beside the program, so the last step is a rename on one file system.
  [ -d "$bin" ] || (umask 022 && mkdir -p "$bin") 2>/dev/null ||
    fail "Không tạo được thư mục $bin" "Cannot create the folder $bin"
  [ ! -d "$bin/fpostctl" ] || fail \
    "$bin/fpostctl là một thư mục, hãy dời nó đi" "$bin/fpostctl is a folder, move it away"
  work=
  trap '[ -z "$work" ] || rm -rf "$work"' EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  old_umask=$(umask)
  umask 077
  work=$(mktemp -d "$bin/.fpostctl-install-XXXXXX" 2>/dev/null) ||
    fail "Không ghi được vào $bin" "Cannot write to $bin"

  [ -n "$version" ] || find_version
  # A program that is not there or does not run counts as no version.
  installed=$("$bin/fpostctl" --version 2>/dev/null </dev/null) || installed=
  installed=${installed#fpostctl }
  if is_version "$installed" &&
    [ "$(printf '%s\n' "$installed" "$version" | newest)" = "$installed" ]; then
    if [ -n "${FPOSTCTL_VERSION:-}" ] && [ "$installed" != "$version" ]; then
      say "Máy đã có fpostctl $installed, mới hơn $version, nên giữ nguyên" \
        "fpostctl $installed is already here and newer than $version, so it stays"
    else
      say "Máy đã có fpostctl $installed, giữ nguyên" "fpostctl $installed is already here, kept"
    fi
  else
    install_version
  fi
  rm -rf "$work"
  work=
  umask "$old_umask"

  # With sudo the folder may not be searched (Fedora and its relatives): then the full path.
  command=fpostctl
  [ "$(command -v fpostctl)" = "$bin/fpostctl" ] || command=$bin/fpostctl
  if ! (: </dev/tty) 2>/dev/null; then
    fail "Để tạo blog, hãy mở terminal và chạy: $sudo$command init" \
      "To set up the blog, run this in a terminal: $sudo$command init"
  fi
  # Ctrl-C is for init to handle: wait for it, then pass on its exit code. (A trap, not
  # `trap ''`, which init would inherit.)
  trap : INT
  code=0
  "$bin/fpostctl" init </dev/tty || code=$?
  # After 2 (such as a blog that is already here) init has said itself what to do.
  case $code in
    0 | 2) ;;
    *) say "Chưa xong. Để làm tiếp, hãy chạy: $sudo$command init" \
      "Not finished. To go on, run: $sudo$command init" >&2 ;;
  esac
  exit "$code"
}

main
