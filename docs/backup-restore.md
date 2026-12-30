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

Stopping Studio ensures SQLite WAL frames are cleanly checkpointed before archiving:

```bash
# systemd host:
sudo systemctl stop comicsol-studio
sudo tar -czf /var/backups/comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz \
  -C /var/lib comicsol-studio
sudo systemctl start comicsol-studio

# Docker Compose:
docker compose -f compose.yaml stop
docker run --rm -v comicsol_studio_data:/data:ro -v /var/backups:/backup \
  debian:bookworm-slim tar -czf /backup/comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz -C /data .
docker compose -f compose.yaml start
```

Keep backups restricted (`chmod 0600`) because `login.sqlite3` contains salted password hashes
and active session hashes.

## Restore and Verification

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
