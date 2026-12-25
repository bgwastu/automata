#!/bin/sh
# Install or upgrade Automata on a Linux host with Docker.
# See docs/setup.md for the first-deploy guide.
set -eu

repo=${RELEASE_REPO:-bgwastu/automata}
[ "$(uname -s)" = Linux ] || { echo "Automata requires a Linux server" >&2; exit 1; }
case $(uname -m) in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
command -v systemctl >/dev/null || { echo "Automata requires systemd" >&2; exit 1; }
command -v openssl >/dev/null && openssl version | grep -q '^OpenSSL [3-9]' || {
  echo "install OpenSSL 3 or newer, which verifies the release signature" >&2
  exit 1
}
command -v docker >/dev/null || { echo "install Docker first: https://docs.docker.com/engine/install/" >&2; exit 1; }
docker compose version >/dev/null 2>&1 || {
  echo "install the Docker Compose plugin: https://docs.docker.com/compose/install/linux/" >&2
  exit 1
}

name=automata-$arch-linux
url=https://github.com/$repo/releases/latest/download/$name
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/$name" "$url"
curl -fsSL -o "$tmp/$name.sig" "$url.sig"
# The release signing key. Self-updates check the same one.
cat > "$tmp/release.pem" <<'KEY'
-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAsaRr21Cxnmgmn8fd9RFmjMGZA9nuCiGN71v3XJVswjw=
-----END PUBLIC KEY-----
KEY
openssl pkeyutl -verify -pubin -inkey "$tmp/release.pem" -rawin -in "$tmp/$name" -sigfile "$tmp/$name.sig" >/dev/null || {
  echo "the download does not match the release signing key" >&2
  exit 1
}
install -m 755 "$tmp/$name" /usr/local/bin/automata

mkdir -p /etc/automata
if [ ! -f /etc/automata/env ]; then
  umask 077
  cat > /etc/automata/env <<'ENV'
# Infra repo with automata.yml and apps/<name>/. Append #branch for a branch other than main,
# or give the absolute path of a local folder.
INFRA_REPO=owner/infra
# Fine-grained token with read access to the infra repo and app repos.
GITHUB_TOKEN=
# Unlocks the secrets in the infra repo, and backups. Keep a copy somewhere else.
AUTOMATA_PASSWORD=
# Cloudflare, dashboard and webhook credentials go under env in automata.yml, encrypted.
ENV
  fresh=1
fi

cat > /etc/systemd/system/automata.service <<'UNIT'
[Unit]
Description=Automata
After=docker.service network-online.target
Wants=docker.service network-online.target

[Service]
EnvironmentFile=/etc/automata/env
ExecStart=/usr/local/bin/automata
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
UNIT

# cloudflared reaches the dashboard through the automata network's gateway.
if command -v ufw >/dev/null && ufw status | grep -q "Status: active"; then
  port=$(sed -n 's/^PORT=//p' /etc/automata/env)
  ufw allow in on automata0 to any port "${port:-8080}" proto tcp >/dev/null
fi

systemctl daemon-reload
if [ "${fresh:-}" = 1 ]; then
  systemctl enable automata >/dev/null
  echo "installed $(/usr/local/bin/automata --version). Fill in /etc/automata/env, then: systemctl start automata"
else
  systemctl restart automata
  echo "upgraded to $(/usr/local/bin/automata --version)"
fi
