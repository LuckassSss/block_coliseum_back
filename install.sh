#!/usr/bin/env bash
# Installs or updates the Block Coliseum backend on an Ubuntu server (22.04 or 24.04).
# On the server, from this folder:  sudo ./install.sh
# Safe to run again (after git pull, for example): it keeps .env and all data,
# pulls new images and restarts what changed.
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

DOMAIN="${DOMAIN:-discopok.fun}"
BACKUPS=/var/backups/block_coliseum

say() { printf '\n\033[1;33m== %s\033[0m\n' "$*"; }
warn() { printf '\033[1;31mWARNING: %s\033[0m\n' "$*"; }

[ "$(id -u)" = 0 ] || { echo "Run as root: sudo ./install.sh"; exit 1; }
. /etc/os-release
[ "$ID" = ubuntu ] || warn "made for Ubuntu, this is $PRETTY_NAME"

# download.docker.com and Docker Hub are blocked in some regions (they redirect to
# www.docker.com, 404). An earlier version of this script added that apt repository;
# remove it, or every apt-get update fails.
if [ -f /etc/apt/sources.list.d/docker.list ] && ! dpkg -s docker-ce >/dev/null 2>&1; then
	rm -f /etc/apt/sources.list.d/docker.list /etc/apt/keyrings/docker.asc
fi

say "System packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -yq ca-certificates curl openssl ufw dnsutils cron

if ! docker compose version >/dev/null 2>&1; then
	say "Docker (Ubuntu packages)"
	apt-get install -yq docker.io docker-compose-v2
fi

# Pull Docker Hub images through Google's public mirror; Docker falls back to Hub itself.
if [ ! -f /etc/docker/daemon.json ]; then
	say "Docker image mirror: mirror.gcr.io"
	mkdir -p /etc/docker
	echo '{ "registry-mirrors": ["https://mirror.gcr.io"] }' > /etc/docker/daemon.json
	systemctl restart docker 2>/dev/null || true
fi
systemctl enable --now docker cron

if [ ! -f .env ]; then
	say "Secrets: creating .env"
	r() { openssl rand -hex 24; }
	cat > .env <<EOF
# Written by install.sh on $(date -u +%F). Keep this file private and backed up:
# losing it means losing the database password and the admin console login.
COMPOSE_PROFILES=prod
DOMAIN=$DOMAIN
POSTGRES_PASSWORD=$(r)
$(grep '^NAKAMA_SERVER_KEY=' .env.example)
NAKAMA_SESSION_KEY=$(r)
NAKAMA_REFRESH_KEY=$(r)
NAKAMA_HTTP_KEY=$(r)
NAKAMA_CONSOLE_USER=admin
NAKAMA_CONSOLE_PASSWORD=$(r)
NAKAMA_CONSOLE_SIGNING_KEY=$(r)
EOF
else
	say "Secrets: keeping existing .env"
fi
chmod 600 .env

say "Firewall: SSH, HTTP, HTTPS only"
SSH_PORT=$(sshd -T 2>/dev/null | awk '/^port /{print $2; exit}')
ufw allow "${SSH_PORT:-22}/tcp" # first, so enabling the firewall never cuts this SSH session
ufw allow 80/tcp
ufw allow 443/tcp
ufw allow 443/udp
ufw --force enable

say "DNS check for $DOMAIN"
MY_IP=$(curl -fsS4 -m 10 https://api.ipify.org || echo "?")
DNS_IP=$(dig +short A "$DOMAIN" @1.1.1.1 | tail -n1)
if [ "$MY_IP" = "$DNS_IP" ]; then
	echo "$DOMAIN -> $DNS_IP (this server)"
else
	warn "$DOMAIN points to '$DNS_IP' but this server is '$MY_IP'. The HTTPS certificate can't be issued until the A record points here."
fi

say "Starting Postgres, Nakama and Caddy"
docker compose pull -q
docker compose up -d --remove-orphans

say "Waiting for https://$DOMAIN"
ok=""
for _ in $(seq 1 60); do
	if curl -fsS -m 5 "https://$DOMAIN/healthcheck" >/dev/null 2>&1; then ok=1; break; fi
	sleep 3
done
if [ -n "$ok" ]; then
	echo "Server is up over HTTPS."
else
	warn "no answer on https://$DOMAIN/healthcheck yet. See: docker compose logs caddy nakama"
fi

say "Daily database backup at 03:30 (kept 14 days) in $BACKUPS"
mkdir -p "$BACKUPS"
chmod 700 "$BACKUPS"
cat > /etc/cron.d/block_coliseum_backup <<EOF
SHELL=/bin/bash
30 3 * * * root set -o pipefail; cd $PWD && docker compose exec -T postgres pg_dump -U nakama nakama | gzip > $BACKUPS/nakama-\$(date +\%F).sql.gz && find $BACKUPS -name '*.sql.gz' -mtime +14 -delete
EOF

docker compose ps --format 'table {{.Service}}\t{{.Status}}'
cat <<EOF

Done.
  Game API:       https://$DOMAIN
  Secrets:        $PWD/.env (copy it somewhere safe)
  Admin console:  on your computer run  ssh -L 7351:127.0.0.1:7351 <user>@$DOMAIN
                  then open http://127.0.0.1:7351 (login: admin / NAKAMA_CONSOLE_PASSWORD in .env)
  Logs:           docker compose logs -f nakama
  Backups:        $BACKUPS
EOF
