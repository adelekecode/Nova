#!/bin/sh
# Starts the console that the GitHub Action just sent. It can also be run by hand, and does nothing twice.
set -eu
cd "$(dirname "$0")"

if [ -f image.tar.gz ]; then
	gunzip -c image.tar.gz | docker load
	rm image.tar.gz
fi

# Cloudflare's addresses rarely change. If they can't be read, the last ones stay.
if v4=$(curl -fsS -m 20 https://www.cloudflare.com/ips-v4) && v6=$(curl -fsS -m 20 https://www.cloudflare.com/ips-v6); then
	printf '@outside not remote_ip %s\n' "$(printf '%s\n%s\n' "$v4" "$v6" | tr -s '\n' ' ')" > caddy/cloudflare.new
	mv caddy/cloudflare.new caddy/cloudflare.caddy
fi
[ -f caddy/cloudflare.caddy ] || { echo "Cloudflare's addresses couldn't be read." >&2; exit 1; }
for file in .env caddy/origin.pem caddy/origin.key; do
	[ -f "$file" ] || { echo "$file is missing. README.md says what goes in it." >&2; exit 1; }
done

# Caddy only reads its settings when it starts, so it starts again when they changed.
settings=$(cat caddy/Caddyfile caddy/cloudflare.caddy | cksum)
docker compose up -d --remove-orphans
if [ "$settings" != "$(cat .caddy-settings 2>/dev/null || true)" ]; then
	docker compose restart caddy
	echo "$settings" > .caddy-settings
fi
docker image prune -f > /dev/null
