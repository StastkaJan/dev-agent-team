#!/usr/bin/env bash
# Bare-metal deploy of dat-org and dat-relay to an SSH host with systemd: builds both in release mode, stages the
# binaries, the relay service key, two systemd units, a journald drop-in and a Caddy example, copies them to a
# private dir under the remote user's home and runs the staged install.sh there with sudo, which installs them,
# (re)starts both units and always removes the staging dir with its key copy. The TLS proxy is never touched: the
# Caddy example lands in <etc> for the operator to merge. Run with --dry-run first.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/deploy-org-relay.sh [--config <file>] [--host <ssh target>] [--relay-domain <name>] [--org-domain <name>]
                                   [--key-file <local path>] [--prefix /opt/dat] [--etc /etc/dat]
                                   [--org-port 8788] [--relay-port 8787] [--no-build] [--dry-run] [--help]

Deploys dat-org and dat-relay to <ssh target> (a user who may sudo), as the systemd units dat-org.service and
dat-relay.service, each under its own unprivileged system user, both listening on 127.0.0.1 only.

  --config <file>        KEY=value lines (HOST, RELAY_DOMAIN, ORG_DOMAIN, KEY_FILE, PREFIX, ETC, ORG_PORT,
                         RELAY_PORT; # comments), read as data, never sourced; flags override it.
                         See deploy/org-relay/deploy.env.example.
  --host <ssh target>    e.g. deploy@relay-host.example.test (required)
  --relay-domain <name>  the relay's public name, e.g. relay.example.test (required)
  --org-domain <name>    the org service's public name, e.g. org.example.test (required)
  --key-file <path>      the relay service key on this machine; created with `dat-org admin relay-key` when
                         missing (required). Keep it: both services need the same key.
  --prefix <dir>         where bin/ goes on the host (default /opt/dat)
  --etc <dir>            the key and Caddyfile.example on the host (default /etc/dat)
  --org-port <port>      dat-org's loopback port (default 8788)
  --relay-port <port>    dat-relay's loopback port (default 8787)
  --no-build             use the binaries already in ${CARGO_TARGET_DIR:-target}/release
  --dry-run              print every command instead of running it; stage locally with a placeholder key and
                         keep the staging dir
  --help                 this text
EOF
}

die() {
  echo "deploy-org-relay: $*" >&2
  exit 1
}

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TEMPLATES=$REPO/deploy/org-relay

DRY=0
BUILD=1
CONFIG=
F_HOST='' F_RELAY_DOMAIN='' F_ORG_DOMAIN='' F_KEY_FILE='' F_PREFIX='' F_ETC='' F_ORG_PORT='' F_RELAY_PORT=''
C_HOST='' C_RELAY_DOMAIN='' C_ORG_DOMAIN='' C_KEY_FILE='' C_PREFIX='' C_ETC='' C_ORG_PORT='' C_RELAY_PORT=''

need() {
  [ "$2" -ge 2 ] || die "$1 needs a value"
}

while [ $# -gt 0 ]; do
  case $1 in
    --help | -h)
      usage
      exit 0
      ;;
    --dry-run) DRY=1 ;;
    --no-build) BUILD=0 ;;
    --config) need "$1" $#; CONFIG=$2; shift ;;
    --host) need "$1" $#; F_HOST=$2; shift ;;
    --relay-domain) need "$1" $#; F_RELAY_DOMAIN=$2; shift ;;
    --org-domain) need "$1" $#; F_ORG_DOMAIN=$2; shift ;;
    --key-file) need "$1" $#; F_KEY_FILE=$2; shift ;;
    --prefix) need "$1" $#; F_PREFIX=$2; shift ;;
    --etc) need "$1" $#; F_ETC=$2; shift ;;
    --org-port) need "$1" $#; F_ORG_PORT=$2; shift ;;
    --relay-port) need "$1" $#; F_RELAY_PORT=$2; shift ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
  shift
done

# The config file is data: each line is KEY=value with one of the listed keys, or a # comment, or blank.
if [ -n "$CONFIG" ]; then
  [ -f "$CONFIG" ] && [ -r "$CONFIG" ] || die "--config: cannot read $CONFIG"
  n=0
  while IFS='=' read -r k v || [ -n "$k" ]; do
    n=$((n + 1))
    v=${v%$'\r'}
    case $k in
      '' | '#'*) continue ;;
      HOST) C_HOST=$v ;;
      RELAY_DOMAIN) C_RELAY_DOMAIN=$v ;;
      ORG_DOMAIN) C_ORG_DOMAIN=$v ;;
      KEY_FILE) C_KEY_FILE=$v ;;
      PREFIX) C_PREFIX=$v ;;
      ETC) C_ETC=$v ;;
      ORG_PORT) C_ORG_PORT=$v ;;
      RELAY_PORT) C_RELAY_PORT=$v ;;
      *) die "$CONFIG:$n: not one of HOST, RELAY_DOMAIN, ORG_DOMAIN, KEY_FILE, PREFIX, ETC, ORG_PORT, RELAY_PORT" ;;
    esac
  done <"$CONFIG"
fi

HOST=${F_HOST:-$C_HOST}
RELAY_DOMAIN=${F_RELAY_DOMAIN:-$C_RELAY_DOMAIN}
ORG_DOMAIN=${F_ORG_DOMAIN:-$C_ORG_DOMAIN}
KEY_FILE=${F_KEY_FILE:-$C_KEY_FILE}
PREFIX=${F_PREFIX:-${C_PREFIX:-/opt/dat}}
ETC=${F_ETC:-${C_ETC:-/etc/dat}}
ORG_PORT=${F_ORG_PORT:-${C_ORG_PORT:-8788}}
RELAY_PORT=${F_RELAY_PORT:-${C_RELAY_PORT:-8787}}

# Validated against a safe grammar, never escaped: everything below may go into sed, a unit file, install.sh and
# a remote command line as it is.
[ -n "$HOST" ] || die "--host (HOST) is required"
[ -n "$RELAY_DOMAIN" ] || die "--relay-domain (RELAY_DOMAIN) is required"
[ -n "$ORG_DOMAIN" ] || die "--org-domain (ORG_DOMAIN) is required"
[ -n "$KEY_FILE" ] || die "--key-file (KEY_FILE) is required"
[[ $HOST =~ ^([A-Za-z0-9._-]+@)?[A-Za-z0-9][A-Za-z0-9.-]*$ ]] || die "--host: $HOST is not a plain [user@]host"
for d in "$RELAY_DOMAIN" "$ORG_DOMAIN"; do
  [[ $d =~ ^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$ ]] || die "not a lowercase domain name: $d"
done
for p in "$PREFIX" "$ETC"; do
  [[ $p =~ ^/[A-Za-z0-9._/-]+$ ]] || die "not an absolute path of [A-Za-z0-9._/-]: $p"
done
for p in "$ORG_PORT" "$RELAY_PORT"; do
  [[ $p =~ ^[1-9][0-9]{0,4}$ ]] && [ "$p" -le 65535 ] || die "not a port (1-65535): $p"
done
[ "$ORG_PORT" != "$RELAY_PORT" ] || die "--org-port and --relay-port must differ"
[[ $KEY_FILE != -* && $KEY_FILE != *$'\n'* ]] || die "--key-file: not a usable path: $KEY_FILE"

# One shell word, quoted only when it needs it, so a printed command runs as printed when pasted.
quote() {
  if [[ $1 =~ ^[A-Za-z0-9@%+=:,./_-]+$ ]]; then
    printf '%s' "$1"
  else
    local sq="'" esc="'\\''"
    printf "'%s'" "${1//$sq/$esc}"
  fi
}

run() {
  if [ "$DRY" = 1 ]; then
    printf '+'
    for a in "$@"; do
      printf ' '
      quote "$a"
    done
    printf '\n'
  else
    "$@"
  fi
}

TARGET=${CARGO_TARGET_DIR:-$REPO/target}

echo "== build"
if [ "$BUILD" = 1 ]; then
  run cargo build --release --manifest-path "$REPO/Cargo.toml" -p dat-org -p dat-relay
else
  echo "skipped (--no-build)"
fi

echo "== key"
if [ -e "$KEY_FILE" ]; then
  [ -f "$KEY_FILE" ] && [ -r "$KEY_FILE" ] || die "--key-file: $KEY_FILE is not a readable file"
  echo "using $KEY_FILE"
else
  [ "$DRY" = 1 ] || [ -x "$TARGET/release/dat-org" ] || die "no $TARGET/release/dat-org to create the key with"
  run "$TARGET/release/dat-org" admin relay-key "$KEY_FILE"
fi

echo "== stage"
umask 077
STAGE=$(mktemp -d "${TMPDIR:-/tmp}/dat-deploy.XXXXXX")
REMOTE=''
# Not in a dry run (which keeps the stage): the local stage always goes, and so does the remote one (best effort)
# while it may still hold a key copy, on an error and on Ctrl-C alike.
cleanup() {
  rm -rf "$STAGE"
  if [ -n "$REMOTE" ]; then
    ssh -- "$HOST" "rm -rf \"$REMOTE\"" </dev/null >/dev/null 2>&1 ||
      echo "deploy-org-relay: remove $HOST:$REMOTE by hand (it may hold the key)" >&2
  fi
}
if [ "$DRY" != 1 ]; then
  trap cleanup EXIT
  trap 'exit 130' INT HUP TERM
fi
mkdir "$STAGE/bin"
for b in dat-org dat-relay; do
  if [ -x "$TARGET/release/$b" ]; then
    cp "$TARGET/release/$b" "$STAGE/bin/$b"
  elif [ "$DRY" = 1 ]; then
    printf '#!/bin/sh\necho "%s 0.0.0-dry-run"\n' "$b" >"$STAGE/bin/$b"
  else
    die "no $TARGET/release/$b (build it, or drop --no-build)"
  fi
  chmod 0755 "$STAGE/bin/$b"
done

render() {
  sed -e "s|@PREFIX@|$PREFIX|g" -e "s|@ETC@|$ETC|g" -e "s|@ORG_PORT@|$ORG_PORT|g" \
    -e "s|@RELAY_PORT@|$RELAY_PORT|g" -e "s|@RELAY_DOMAIN@|$RELAY_DOMAIN|g" -e "s|@ORG_DOMAIN@|$ORG_DOMAIN|g"
}
render <"$TEMPLATES/dat-org.service.in" >"$STAGE/dat-org.service"
render <"$TEMPLATES/dat-relay.service.in" >"$STAGE/dat-relay.service"
render <"$TEMPLATES/Caddyfile.example.in" >"$STAGE/Caddyfile.example"
cp "$TEMPLATES/journald@dat.conf" "$STAGE/journald@dat.conf"
cp "$TEMPLATES/dat-caddy-logs.service" "$TEMPLATES/dat-caddy-logs.timer" "$STAGE/"
if [ "$DRY" = 1 ]; then
  # Never a copy of a real key in a dry run, even when the key file exists.
  printf 'dry-run\n' >"$STAGE/relay.key"
else
  cp "$KEY_FILE" "$STAGE/relay.key"
fi
chmod 0600 "$STAGE/relay.key"
: >"$STAGE/.dat-deploy-stage"

# Runs as root on the host. Only absolute paths under its own dir; without the marker it deletes nothing; with it,
# the dir and its key copy go whatever happens.
render >"$STAGE/install.sh" <<'EOF'
#!/bin/sh
set -eu
S=$(cd "$(dirname "$0")" && pwd)
[ -f "$S/.dat-deploy-stage" ] || { echo "not a dat deploy staging dir: $S" >&2; exit 1; }
trap 'rm -rf "$S"' EXIT
trap 'exit 130' INT HUP TERM
"$S/bin/dat-org" --version >/dev/null
"$S/bin/dat-relay" --version >/dev/null
for u in dat-org dat-relay; do
  id "$u" >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin "$u"
done
install -d -m 0755 '@PREFIX@/bin' '@ETC@'
install -m 0755 "$S/bin/dat-org" "$S/bin/dat-relay" '@PREFIX@/bin/'
install -m 0600 -o root -g root "$S/relay.key" '@ETC@/relay.key'
install -m 0644 "$S/dat-org.service" "$S/dat-relay.service" /etc/systemd/system/
install -m 0644 "$S/dat-caddy-logs.service" "$S/dat-caddy-logs.timer" /etc/systemd/system/
J=0
cmp -s "$S/journald@dat.conf" /etc/systemd/journald@dat.conf || J=1
install -m 0644 "$S/journald@dat.conf" /etc/systemd/journald@dat.conf
install -m 0644 "$S/Caddyfile.example" '@ETC@/'
systemctl daemon-reload
[ "$J" = 0 ] || systemctl try-restart systemd-journald@dat.service
systemctl enable dat-org.service dat-relay.service
systemctl enable --now dat-caddy-logs.timer
systemctl restart dat-org.service
systemctl restart dat-relay.service
systemctl is-active dat-org.service dat-relay.service
EOF
chmod 0700 "$STAGE/install.sh"

echo "== ship"
# Under the remote user's home, not /tmp: a noexec /tmp would stop install.sh's --version checks.
# shellcheck disable=SC2016 # $HOME is the remote one
MKDIR='umask 077 && mktemp -d "$HOME/.dat-deploy.XXXXXX"'
if [ "$DRY" = 1 ]; then
  run ssh -- "$HOST" "$MKDIR"
  # Printed only: the remote shell expands it (and scp takes it home-relative) when the commands are pasted.
  # shellcheck disable=SC2016
  R='$HOME/.dat-deploy.DRYRUN'
  DEST=.dat-deploy.DRYRUN/
else
  R=$(ssh -- "$HOST" "$MKDIR")
  [[ $R =~ ^/[A-Za-z0-9._/-]*/\.dat-deploy\.[A-Za-z0-9]+$ ]] || die "unexpected remote staging dir: $R"
  REMOTE=$R
  DEST=$R/
fi
run scp -rq -- "$STAGE/." "$HOST:$DEST"

echo "== install"
# The wrapper outlives a Ctrl-C (ssh -t delivers it to the remote foreground group) and a dropped connection, so
# its cleanup always runs; sudo and install.sh still get the signal (a caught signal is default again in children).
run ssh -t -- "$HOST" "trap : INT HUP TERM; sudo sh \"$R/install.sh\"; rc=\$?; rm -rf \"$R\"; exit \$rc"
REMOTE=''

echo "== next steps"
cat <<EOF
- Check $ETC/Caddyfile.example with \`caddy adapt\`, merge it into the host's Caddy config and reload Caddy; this
  script never touches Caddy.
- Create an org (prints its first admin token once; replace example-org):
    ssh -t -- $HOST sudo -u dat-org $PREFIX/bin/dat-org admin --db /var/lib/dat-org/org.db create-org example-org
- The Caddy access logs in /var/log/caddy are aged out daily by dat-caddy-logs.timer (installed and started),
  even when a site is idle; keep Caddyfile.example's log paths.
- Logs (kept 14 days):
    ssh -- $HOST journalctl --namespace=dat -u dat-relay
    ssh -- $HOST journalctl --namespace=dat -u dat-org
EOF

if [ "$DRY" = 1 ]; then
  echo "staged: $STAGE"
fi
