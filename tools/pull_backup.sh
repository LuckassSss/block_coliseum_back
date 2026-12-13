#!/bin/sh
# Copies the newest daily database backup from the VPS to backups/ on this computer,
# and keeps only that one file here. The VPS keeps its own 7 days.
# One SSH connection, so at most one password prompt.
#   tools/pull_backup.sh                  from root@195.209.213.51
#   VPS=root@other.host tools/pull_backup.sh
set -eu

VPS=${VPS:-root@195.209.213.51}
REMOTE=/var/backups/block_coliseum
cd "$(dirname "$0")/.."
DEST=backups

mkdir -p "$DEST"
chmod 700 "$DEST"
TMP=$(mktemp -d "$DEST/.pull.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

echo "Downloading the newest backup from $VPS ..."
ssh "$VPS" "cd $REMOTE && f=\$(ls -1t *.sql.gz | head -1) && [ -n \"\$f\" ] && tar cf - \"\$f\"" \
	| tar xf - -C "$TMP"

NEW=$(ls "$TMP"/*.sql.gz 2>/dev/null | head -1)
if [ -z "$NEW" ]; then
	echo "No backup found in $REMOTE on $VPS." >&2
	exit 1
fi
gzip -t "$NEW" || { echo "The downloaded file is damaged; kept the old one." >&2; exit 1; }

NAME=$(basename "$NEW")
mv "$NEW" "$DEST/$NAME"
chmod 600 "$DEST/$NAME"
find "$DEST" -maxdepth 1 -name '*.sql.gz' ! -name "$NAME" -delete
echo "Saved $(pwd)/$DEST/$NAME ($(du -h "$DEST/$NAME" | cut -f1))"
