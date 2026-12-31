# Backup and Restore Procedure

All persistent Comic Sol Studio state lives inside `COMICSOL_STUDIO_DATA_ROOT`
(default `/var/lib/comicsol-studio`):

```
<data_root>/
  studio.sqlite3        # projects, creations, runs, events, meta (WAL mode)
  login.sqlite3         # owner credentials hash, sessions, attempts (mode 0600)
  projects/<id>/...     # canonical Comic Sol engine project directories
  exports/<id>/...      # exported portable .comic-sol-handoff archives
  trash/...             # soft-deleted project containers
  cache/...             # regenerable WebP thumbnails
  staging/...           # transient upload/candidate files
```

## Cold Backup (Recommended)

Stopping Studio ensures SQLite WAL frames are cleanly checkpointed before archiving.

### systemd host

```bash
sudo systemctl stop comicsol-studio
sudo tar -czf /var/backups/comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz \
  -C /var/lib comicsol-studio
sudo systemctl start comicsol-studio
```

### Docker Compose

Docker Compose prefixes named volumes with the Compose project name
(`<project>_comicsol_studio_data`), so never pass a bare literal `comicsol_studio_data`
volume name to `docker run -v` (which can silently create and archive an empty volume).
Reuse the stopped service container's exact mounts via `--volumes-from`:

```bash
BACKUP_FILE="comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz"
docker compose -f compose.yaml stop comicsol-studio
CID=$(docker compose -f compose.yaml ps -aq comicsol-studio)
test -n "$CID"

docker run --rm --volumes-from "$CID":ro -v /var/backups:/backup \
  debian:trixie-slim tar -czf "/backup/$BACKUP_FILE" -C /var/lib/comicsol-studio .

# Verify both SQLite databases and project data are present before restarting:
tar -tzf "/var/backups/$BACKUP_FILE" | grep -E '^\./(studio\.sqlite3|login\.sqlite3|projects/)'

docker compose -f compose.yaml start comicsol-studio
```

Keep backups restricted (`chmod 0600`) because `login.sqlite3` contains salted password hashes
and active session hashes.

## Restore and Verification

### systemd host

1. Stop Studio.
2. Move any existing data root aside as a safety copy:
   ```bash
   sudo mv /var/lib/comicsol-studio /var/lib/comicsol-studio.pre-restore
   ```
3. Extract the backup archive with preserved ownership and permissions (`comicsol:comicsol`,
   `login.sqlite3` mode `0600`).
4. Reset the owner login to revoke any sessions captured inside the backup:
   ```bash
   sudo -u comicsol /usr/local/bin/comicsol-studio \
     --data-root /var/lib/comicsol-studio --set-login
   ```
5. Start Studio and verify:
   - `curl -fsS http://127.0.0.1:8766/healthz` returns `{"status":"ok"}`.
   - Sign in at `/login` and confirm existing projects open, display panels/pages, and pass
     `GET /api/projects/<id>/validation`.
6. Remove `.pre-restore` only after verification succeeds.

### Docker Compose

To verify a backup against a disposable volume (or restore into the service's actual
Compose-prefixed volume without changing the volume name in `compose.yaml`):

```bash
# Inspect the actual Compose-managed volume name bound to /var/lib/comicsol-studio:
CID=$(docker compose -f compose.yaml ps -aq comicsol-studio)
DATA_VOL=$(docker inspect --format \
  '{{ range .Mounts }}{{ if eq .Destination "/var/lib/comicsol-studio" }}{{ .Name }}{{ end }}{{ end }}' \
  "$CID")
echo "Resolved Compose data volume: $DATA_VOL"

# Stop Studio before restoring into $DATA_VOL (or pass a fresh disposable volume name to test):
docker compose -f compose.yaml stop comicsol-studio
docker run --rm -v "${DATA_VOL}:/var/lib/comicsol-studio" -v /var/backups:/backup:ro \
  debian:trixie-slim sh -c '
    rm -rf /var/lib/comicsol-studio/* /var/lib/comicsol-studio/.[!.]* &&
    tar -xzf "/backup/'"$BACKUP_FILE"'" -C /var/lib/comicsol-studio &&
    chown -R 10001:10001 /var/lib/comicsol-studio &&
    chmod 0600 /var/lib/comicsol-studio/login.sqlite3
  '

# Reset owner login to revoke any sessions captured in the archive, then restart:
docker compose -f compose.yaml run --rm comicsol-studio \
  /usr/local/bin/comicsol-studio --data-root /var/lib/comicsol-studio --set-login
docker compose -f compose.yaml start comicsol-studio
```
