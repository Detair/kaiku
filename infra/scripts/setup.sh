#!/usr/bin/env bash
# Set up your own Kaiku server: writes infra/compose/.env with fresh secrets,
# starts the stack and creates the bucket for uploads.
#
# Usage (from a checkout of the release you want to run):
#   infra/scripts/setup.sh --domain chat.example.com --email you@example.com
#
# Options:
#   --domain NAME      name of the server; must lead to this host (or to the
#                      router in front of it) from the internet
#   --email ADDRESS    for the Let's Encrypt certificate
#   --version VERSION  release to run (default: the release tag checked out)
#   --lan-ip IP        address of this host in its own network (default: found)
#   --public-ip IP     fixed public address of this host. Also turns on the TURN
#                      server, for people in networks that block UDP. Leave it
#                      out when the address changes (most home connections):
#                      voice then follows the domain name.
#   --no-start         only write .env
#
# Needs Docker with Compose v2, openssl and curl. It installs nothing, opens no
# firewall port and never changes an existing .env.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
COMPOSE_DIR="${COMPOSE_DIR:-$REPO_DIR/infra/compose}"
ENV_FILE="$COMPOSE_DIR/.env"
BUCKET=voicechat

die() { echo "Error: $*" >&2; exit 1; }
usage() { sed -n '2,/^set -euo/{/^set -euo/!s/^# \{0,1\}//p}' "${BASH_SOURCE[0]}"; }

DOMAIN="" EMAIL="" VERSION="" LAN_IP="" PUBLIC_IP="" START=1
while [ $# -gt 0 ]; do
    case "$1" in
        --domain | --email | --version | --lan-ip | --public-ip)
            [ $# -ge 2 ] || die "$1 needs a value"
            case "$1" in
                --domain) DOMAIN="$2" ;;
                --email) EMAIL="$2" ;;
                --version) VERSION="${2#v}" ;;
                --lan-ip) LAN_IP="$2" ;;
                --public-ip) PUBLIC_IP="$2" ;;
            esac
            shift 2
            ;;
        --no-start) START=0; shift ;;
        -h | --help) usage; exit 0 ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
done

is_ipv4() {
    local part parts
    [[ "$1" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || return 1
    IFS=. read -ra parts <<<"$1"
    for part in "${parts[@]}"; do [ "$((10#$part))" -le 255 ] || return 1; done
}

# --- Check everything before anything is written -------------------------------
[ ! -e "$ENV_FILE" ] || die "$ENV_FILE exists already. This server is set up; to update it see docs/ops/upgrade-playbook.md"
command -v openssl >/dev/null || die "openssl is missing"
if [ "$START" = 1 ]; then
    docker compose version >/dev/null 2>&1 || die "Docker with Compose v2 is missing: https://docs.docker.com/engine/install/"
fi

if [ -t 0 ]; then
    [ -n "$DOMAIN" ] || read -rp "Domain of your server (e.g. chat.example.com): " DOMAIN
    [ -n "$EMAIL" ] || read -rp "E-mail address for the Let's Encrypt certificate: " EMAIL
fi
[[ "$DOMAIN" =~ ^([A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?\.)+[A-Za-z]([A-Za-z0-9-]*[A-Za-z0-9])?$ ]] \
    || die "--domain needs a name such as chat.example.com, without https://"
[[ "$EMAIL" =~ ^[^[:space:]@\$\"\'\#]+@[^[:space:]@\$\"\'\#]+$ ]] || die "--email needs an e-mail address"

if [ -z "$VERSION" ]; then
    VERSION="$(git -C "$REPO_DIR" describe --tags --exact-match 2>/dev/null || true)"
    VERSION="${VERSION#v}"
    [ -n "$VERSION" ] || die "no release is checked out: use 'git checkout v<version>' or --version"
fi
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || die "--version needs a version such as 1.0.0"

if [ -z "$LAN_IP" ]; then
    # The address this host uses towards the internet; nothing is sent.
    LAN_IP="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1 || true)"
    [ -n "$LAN_IP" ] || die "could not find this host's address, name it with --lan-ip"
fi
is_ipv4 "$LAN_IP" || die "--lan-ip needs an IPv4 address"
[ -z "$PUBLIC_IP" ] || is_ipv4 "$PUBLIC_IP" || die "--public-ip needs an IPv4 address"

# --- Settings and secrets -------------------------------------------------------
JWT_PEM="$(openssl genpkey -algorithm Ed25519)"
b64() { openssl base64 -A; }

# TURN hands out addresses that must be fixed, so it runs only with --public-ip.
STUN="" TURN="" COTURN=0
if [ -n "$PUBLIC_IP" ]; then
    COTURN=1
    STUN="stun:$DOMAIN:3478"
    TURN="turn:$DOMAIN:3478,turn:$DOMAIN:3478?transport=tcp"
fi

umask 077
TMP_ENV="$(mktemp "$COMPOSE_DIR/.env.XXXXXX")"
trap 'rm -f "$TMP_ENV"' EXIT
cat >"$TMP_ENV" <<ENV
# Written by infra/scripts/setup.sh. All settings: .env.example and
# docs/admin-guide/configuration/environment.md.
# Keep a copy off this host: the backups do not contain it.

KAIKU_VERSION=$VERSION
DOMAIN=$DOMAIN
ACME_EMAIL=$EMAIL
CORS_ALLOWED_ORIGINS=https://$DOMAIN

# Secrets
POSTGRES_PASSWORD=$(openssl rand -hex 24)
VALKEY_PASSWORD=$(openssl rand -hex 24)
JWT_PRIVATE_KEY=$(b64 <<<"$JWT_PEM")
JWT_PUBLIC_KEY=$(openssl pkey -pubout <<<"$JWT_PEM" | b64)
MFA_ENCRYPTION_KEY=$(openssl rand -hex 32)

# Uploads: the bundled storage
S3_ENDPOINT=http://rustfs:9000
S3_BUCKET=$BUCKET
S3_ACCESS_KEY=$(openssl rand -hex 12)
S3_SECRET_KEY=$(openssl rand -hex 24)

# Voice: the name for people outside, the address for people in your network
VOICE_ADVERTISE_ADDRESSES=$DOMAIN,$LAN_IP
PUBLIC_IP=$PUBLIC_IP
RTP_PORT_MIN=10000
RTP_PORT_MAX=10100

# TURN, for people in networks that block UDP (needs a fixed PUBLIC_IP).
# STUN_SERVER empty: apps ask Google's public server for their own address.
COTURN_REPLICAS=$COTURN
STUN_SERVER=$STUN
TURN_SERVER=$TURN
TURN_SHARED_SECRET=$(openssl rand -hex 32)

# Monitoring (docker compose --profile monitoring up -d)
OBSERVABILITY_ENABLED=false
GRAFANA_ADMIN_PASSWORD=$(openssl rand -hex 16)
ENV
mv -n "$TMP_ENV" "$ENV_FILE"
[ ! -e "$TMP_ENV" ] || die "$ENV_FILE appeared meanwhile, nothing changed"
echo "Wrote $ENV_FILE. Keep a copy of it off this host."

# --- Start ----------------------------------------------------------------------
if [ "$START" = 1 ]; then
    cd "$COMPOSE_DIR"
    docker compose pull
    # The server looks for the bucket once, at its start: make it first.
    docker compose up -d rustfs
    echo "Creating the storage for uploads ..."
    made=0
    for _ in $(seq 1 "${BUCKET_TRIES:-30}"); do
        # shellcheck disable=SC2016 # expanded inside the container
        code="$(docker compose exec -T rustfs sh -c 'curl -sS -o /dev/null -w "%{http_code}" -X PUT \
            --aws-sigv4 aws:amz:us-east-1:s3 --user "$RUSTFS_ACCESS_KEY:$RUSTFS_SECRET_KEY" \
            "http://localhost:9000/$1"' _ "$BUCKET" 2>/dev/null || true)"
        if [ "$code" = 200 ]; then made=1; break; fi
        sleep 2
    done
    [ "$made" = 1 ] || die "the storage did not come up (docker compose logs rustfs). Remove $ENV_FILE and the volume compose_rustfs_data to start over, or see docs/admin-guide/ops/deployment.md"
    docker compose up -d
fi

turn_ports=""
[ "$COTURN" = 0 ] || turn_ports="
  TCP+UDP 3478, UDP 49152-49200   TURN"
[ "$START" = 1 ] || echo "Start it with: cd $COMPOSE_DIR && docker compose up -d (uploads: see docs/admin-guide/ops/deployment.md)"
cat <<DONE

Open these ports in the firewall and, at home, forward them on the router to
$LAN_IP (same port numbers on both sides):
  TCP 80, 443                     web, certificate
  UDP 10000-10100                 voice$turn_ports

Then create your account, which becomes the admin:
  1. cd $COMPOSE_DIR && docker compose exec server kaiku-admin setup-code
  2. Open https://$DOMAIN, choose Register and enter the code.
In the desktop and Android apps, enter $DOMAIN as the server address.
DONE
