title: Install on Linux
nav: Linux
description: Install the package on Debian or Ubuntu, or the archive on other distributions, and run Hamster Wheel as a systemd service.
---
You need a 64-bit (x86-64) system with glibc 2.34 or later: Debian 12, Ubuntu 22.04, or anything newer. Alpine Linux uses musl and is not supported.

## Debian and Ubuntu {#deb}

```sh
curl -LO https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel_{{VERSION}}-1_amd64.deb
curl -LO https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel_{{VERSION}}-1_amd64.deb.sha256
sha256sum -c hamster-wheel_{{VERSION}}-1_amd64.deb.sha256
sudo dpkg -i hamster-wheel_{{VERSION}}-1_amd64.deb
```

The package does not start the server, so you can edit the configuration first. When you are ready:

```sh
sudo hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
sudo systemctl enable --now hamster-wheel
curl -i http://127.0.0.1:8080/
```

| Path | What it is |
| --- | --- |
| `/etc/hamster-wheel/hamster.toml` | Your configuration. Upgrades keep your changes |
| `/usr/share/hamster-wheel/public/` | The welcome page |
| `/usr/share/hamster-wheel/php-worker/` | Scripts that run Laravel, Symfony and PSR-15 applications |
| `/var/log/hamster-wheel/` | The place for log files |

## Other distributions {#tarball}

```sh
curl -LO https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz
curl -LO https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz.sha256
sha256sum -c hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz.sha256
tar xzf hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz
cd hamster-wheel-{{VERSION}}-linux-x86_64
./bin/hamster-wheel --config hamster.toml
```

It runs from any folder, without root. To install it as a service, from that folder:

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin hamster-wheel
sudo install -m 0755 bin/hamster-wheel /usr/bin/hamster-wheel
sudo install -d /etc/hamster-wheel /usr/share/hamster-wheel
sudo install -m 0640 -g hamster-wheel hamster.toml /etc/hamster-wheel/hamster.toml
sudo cp -r php-worker public /usr/share/hamster-wheel/
sudo cp systemd/hamster-wheel.service /etc/systemd/system/
sudo systemctl daemon-reload
```

Edit `/etc/hamster-wheel/hamster.toml` before you start the service: set `root` to `/usr/share/hamster-wheel/public` or to your own site.

## Everyday commands {#commands}

| To | Run |
| --- | --- |
| Start, stop, restart | `sudo systemctl start hamster-wheel` (or `stop`, `restart`) |
| Apply a changed configuration | `sudo systemctl reload hamster-wheel` |
| Load new PHP code | `sudo systemctl kill -s USR2 --kill-whom=main hamster-wheel` |
| Load renewed certificates | `sudo systemctl kill -s HUP --kill-whom=main hamster-wheel` |
| See messages | `journalctl -u hamster-wheel -f` |

A reload keeps connections open. If the new configuration has a mistake, the old one stays in use. [Operations](docs:operations#reload) lists the changes that need a restart.

## Give the service access to your site {#permissions}

The service runs as the user `hamster-wheel`, with most of the system read-only to it. This limits the damage if an application is broken into, and it affects your setup in three ways.

**Your files must be readable** by `hamster-wheel`. Put sites under `/var/www` or `/srv`. The service cannot see `/home` at all.

**Folders your application writes to must be allowed.** A Laravel application run by the worker pool writes to `storage` and `bootstrap/cache`. Make them writable by the user:

```sh
sudo chown -R hamster-wheel /var/www/app/storage /var/www/app/bootstrap/cache
sudo systemctl edit hamster-wheel
```

In the editor that opens, add these lines, then save and restart the service:

```ini
[Service]
ReadWritePaths=/var/www/app/storage /var/www/app/bootstrap/cache
```

**Log files** go under `/var/log/hamster-wheel`, which is already writable.

## Upgrade or remove {#upgrade}

To upgrade, download the new `.deb` and install it with `dpkg -i` in the same way. It keeps your configuration and restarts the service if it was running. If the new version cannot read your configuration, the service does not start, and `journalctl -u hamster-wheel` says why.

```sh
sudo apt-get remove hamster-wheel   # keeps the configuration and logs
sudo apt-get purge hamster-wheel    # removes them too
```
