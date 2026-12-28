# Install

zm-api installs as a systemd service in **passive mode** — it serves the REST
API and leaves ZoneMinder's daemons alone, so it is safe to put on a live box.
That is the starting point; [takeover](../guide/takeover.md) is where it is
meant to end up, whenever you choose to switch.

## What you need

**ZoneMinder 1.39.41 or newer.** That is ZoneMinder's development series; the
stable 1.38 and 1.36 releases are too old. Upstream publishes development
builds for Debian and Ubuntu at [zmrepo](https://zmrepo.zoneminder.com).

Check what you have:

```bash
mysql zm -e "SELECT Value FROM Config WHERE Name = 'ZM_DYN_DB_VERSION'"
```

On an older ZoneMinder, [upgrade it first](upgrading.md). zm-api installed
beside one answers every API call with 503 and leaves it alone.

From 1.39.41 up to 1.39.61 zm-api works in passive mode, without the
[settings ZoneMinder added later](upgrading.md#what-an-older-139-does-without).
[Takeover](../guide/takeover.md) needs 1.39.62.

## Packages

```bash
# One .deb per release: ubuntu-26.04, ubuntu-24.04, ubuntu-22.04, debian-13 (Raspberry Pi OS uses debian-13)
sudo apt install ./zm-api_*_debian-13_arm64.deb
sudo dnf install zm-api-*.rpm    # Fedora 45
sudo zypper install zm-api-*.rpm # openSUSE
```

Arch users build from [`packaging/arch/PKGBUILD`](https://github.com/ZoneMinder/zm-api/blob/master/packaging/arch/PKGBUILD)
with `makepkg`.

Installing does three things beyond copying files: it works out which account
the service runs as, generates this install's JWT signing keys into
`/var/lib/zm-api/keys`, and registers the systemd unit. It does **not** start
touching your cameras.

### Check the download

Release files are signed by the GitHub workflow that built them. The
[GitHub CLI](https://cli.github.com) checks that a file is the one we published
for that version:

```bash
gh attestation verify ./zm-api_*_debian-13_arm64.deb \
  --repo ZoneMinder/zm-api --source-ref refs/tags/v3.0.0-alpha.4
```

It prints an error and exits non-zero if the file was changed or came from
somewhere else. `SHA256SUMS` on the release page only tells you that the
download is complete.

## The service account

zm-api runs as the account ZoneMinder runs as. ZoneMinder has no account of its
own. Its daemons run as the web server's user, which differs by distribution,
and it records the choice in `zm.conf`:

| Distribution | `ZM_WEB_USER`:`ZM_WEB_GROUP` |
| --- | --- |
| Debian, Ubuntu, Raspberry Pi OS | `www-data:www-data` |
| Fedora, RHEL, Rocky, Alma | `apache:apache` (`nginx:nginx` on the nginx variant) |
| openSUSE | `wwwrun:www` |
| Arch | `http:http` |

Everything ZoneMinder owns is owned by that account and closed to others:
`zm.conf` with the database password is mode 0640, the events tree and the
socket directory are 0755. A separate account could not read the first or,
after takeover, write the other two. Sharing the account also means a recording
has the same owner whether ZoneMinder or zm-api started the `zmc` that wrote it,
so takeover and revert never leave files the other side cannot delete.

The package reads `ZM_WEB_USER` at install and on every upgrade and writes the
result to a systemd drop-in,
`/etc/systemd/system/zm-api.service.d/10-account.conf`. It never modifies the
account itself. The extra groups the service needs go in the same drop-in. On a
host with no ZoneMinder it creates a dedicated `zoneminder` account instead.

```bash
systemctl show -p User -p Group zm-api      # what it runs as
sudo /usr/share/zm-api/setup-instance.sh    # re-resolve, e.g. after installing
sudo systemctl restart zm-api               # ZoneMinder or changing web server
```

To run as something else, add your own drop-in with `systemctl edit zm-api`. It
sorts after `10-account.conf` and wins.

> **What the first start does to an existing ZoneMinder database.** The `.deb`
> and `.rpm` start the service as part of the install, so this happens then.
>
> - Schema at ZoneMinder 1.39.41 or later: adopted in place. zm-api records
>   which upstream updates the schema already has and creates its own tables.
>   It changes none of ZoneMinder's.
> - Older schema: nothing is changed. zm-api answers 503, and the journal says
>   why. See [Upgrading an existing ZoneMinder](upgrading.md).
>
> zm-api only *warns* when startup migrations fail, so a database left in the
> wrong state gives you a service that looks healthy with features silently
> missing. Back up first, and check `journalctl -u zm-api | grep -i migrat`
> afterwards.

## From source

For platforms without a package, or to test a local build.

You need current stable Rust, a MariaDB/MySQL server with a ZoneMinder schema,
and the FFmpeg development libraries:

```bash
sudo apt install pkg-config libssl-dev \
  libavutil-dev libavcodec-dev libavformat-dev libavfilter-dev \
  libavdevice-dev libswscale-dev libswresample-dev
```

Then:

```bash
git clone https://github.com/ZoneMinder/zm-api.git
cd zm-api
cargo build --release --bins
sudo ./packaging/install.sh
```

`install.sh` lays files out exactly where the packages put them, so a later
package install upgrades cleanly instead of colliding.

## What gets installed

| Path | What |
| --- | --- |
| `/usr/bin/zm-api` | The server |
| `/usr/bin/zm-api-db` | Database migration tool |
| `/usr/bin/zm-api-takeover` | Hands daemon supervision to zm-api, or back |
| `/etc/zm-api/base.toml` | Packaged defaults — replaced on upgrade, don't edit |
| `/etc/zm-api/prod.toml` | Your configuration |
| `/etc/zm-api/zm-api.env` | Environment overrides — wins over both TOML files |
| `/var/lib/zm-api/keys/` | JWT signing keys, generated per install |
| `/var/log/zm-api/` | Logs |

Man pages: `zm-api(8)`, `zm-api.env(5)`, `zm-api-takeover(8)`, `zm-api-db(8)`.

## Next

[First run](first-run.md) covers starting the service and checking it works.
