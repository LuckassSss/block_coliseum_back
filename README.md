# Block Coliseum backend

[Nakama](https://heroiclabs.com/docs/nakama/) game server with PostgreSQL, and
[Caddy](https://caddyserver.com/) for HTTPS, run by Docker Compose.
Players sign up and sign in with a login and password (no email). Nakama needs an email
to create an account, so the game sends a made-up one, `<login>@players.discopok.fun`;
no mail is ever sent to it. Nakama stores only a bcrypt hash of the password
(`users.password` column), never the password itself.

Production: **https://discopok.fun** (server 195.209.213.51, Ubuntu).

## Install or update on the server

The domain's A record must point to the server, and ports 80 and 443 must be free.

```sh
ssh root@195.209.213.51
apt-get update && apt-get install -y git
git clone https://github.com/LuckassSss/block_coliseum_back.git /opt/block_coliseum
cd /opt/block_coliseum
sudo ./install.sh
```

`install.sh` does everything:
- installs Docker from Ubuntu's own packages, and pulls images through Google's Docker Hub
  mirror (`mirror.gcr.io`), because download.docker.com and Docker Hub are blocked in some regions
- creates `.env` with random secrets
- opens only the SSH, HTTP and HTTPS ports in the firewall
- checks the domain's DNS
- starts Postgres, Nakama and Caddy (which gets and renews the Let's Encrypt certificate)
- waits until `https://discopok.fun/healthcheck` answers
- sets up a daily database backup to `/var/backups/block_coliseum` (kept 14 days)

To update later: `cd /opt/block_coliseum && git pull && sudo ./install.sh`.
It keeps `.env` and all data.

**Copy `.env` from the server somewhere safe.** It holds the database password and
the admin console login, and it is not in git.

Admin console (only reachable from the server itself):
`ssh -L 7351:127.0.0.1:7351 root@195.209.213.51`, then open http://127.0.0.1:7351.

Restore a backup:
`gunzip -c /var/backups/block_coliseum/nakama-DATE.sql.gz | docker compose exec -T postgres psql -U nakama nakama`

## Run locally

```sh
cp .env.example .env
docker compose up -d      # Postgres + Nakama only, no Caddy
```

- Client API: `http://127.0.0.1:7350`. Start the game with `BLOCK_SERVER=http://127.0.0.1:7350` to use it.
- Admin console: http://127.0.0.1:7351 (login from `.env`)
- Stop: `docker compose down`. Delete all data too: `docker compose down -v`

Check from the game repo:
`BLOCK_SERVER=http://127.0.0.1:7350 godot --headless --path godot --script res://test_online.gd`
