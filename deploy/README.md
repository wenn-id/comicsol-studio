# Production Deployment: comicsol.com

Two independent surfaces:
- `comicsol.com` — public, *static landing only*, deployed via Cloudflare Pages.
- `studio.comicsol.com` — single-creator Rust application, VPS + Cloudflare Tunnel + Studio password login.

No Python runtime is required on the VPS or in containers.

## 1. Prerequisites

Prepare an Ubuntu host with Git, curl, Rust `1.101.0` (or prebuilt release binaries), enough
storage for PNG/PDF assets, and SSH. Restrict SSH to your IP, use SSH keys, and do not expose
port `8766` publicly. Never commit tokens or environment files to Git.

## 2. VPS Setup (Rust Binary + systemd)

```bash
sudo useradd --system --home-dir /var/lib/comicsol-studio --shell /usr/sbin/nologin comicsol
sudo install -d -o comicsol -g comicsol -m 700 /var/lib/comicsol-studio
sudo install -d -m 700 /etc/comicsol-studio

# Install the pinned native comic-sol engine binary (matching ENGINE_COMMIT)
sudo install -m 0755 /path/to/comic-sol /usr/local/bin/comic-sol

# Build and install the Rust Studio binary and static web/ assets
git clone https://github.com/wenn-id/comicsol-studio.git /opt/comicsol-studio
cd /opt/comicsol-studio
cargo build --release --locked --bin comicsol-studio
sudo install -m 0755 target/release/comicsol-studio /usr/local/bin/comicsol-studio
sudo install -d -m 0755 /usr/local/share/comicsol-studio
sudo cp -a web /usr/local/share/comicsol-studio/web
```

Create `/etc/comicsol-studio/environment` (mode `0600`, root-owned):

```dotenv
COMIC_SOL_BIN=/usr/local/bin/comic-sol
COMICSOL_STUDIO_WEB_DIR=/usr/local/share/comicsol-studio/web
COMICSOL_STUDIO_PUBLIC_ORIGIN=https://studio.comicsol.com
RUST_LOG=info
# Optional provider secrets (keep on VPS only):
# OPENAI_API_KEY=...
# ANTHROPIC_API_KEY=...
```

Configure the owner login and start the service:

```bash
sudo -u comicsol /usr/local/bin/comicsol-studio \
  --data-root /var/lib/comicsol-studio --set-login

sudo chown root:root /etc/comicsol-studio/environment
sudo chmod 0600 /etc/comicsol-studio/environment
sudo cp /opt/comicsol-studio/deploy/comicsol-studio.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now comicsol-studio
curl -fsS http://127.0.0.1:8766/healthz
sudo systemctl status comicsol-studio
```

For Docker Compose deployment, see [docs/container-deployment.md](../docs/container-deployment.md).

## 3. Cloudflare Tunnel

Point your Cloudflare Tunnel public hostname route `studio.comicsol.com` (`HTTP`) to
`http://localhost:8766`. Studio itself protects `/studio/*`, `/api/*`, and `/logout` with
`LoginGuard` + `HostGuard` + `CSRF`.

## 4. Cloudflare Pages Landing

Build the public landing without `/studio/`, `/api/`, or `/demo/`:

```bash
/usr/local/bin/comicsol-studio build-landing \
  --out public_site \
  --studio-origin https://studio.comicsol.com
```

Deploy `public_site` to Cloudflare Pages (`comicsol.com`).

## 5. Upgrades, Backups & Rollback

See [docs/backup-restore.md](../docs/backup-restore.md),
[docs/database-migration.md](../docs/database-migration.md), and
[docs/rollback.md](../docs/rollback.md).
