title: HTTPS, HTTP/2 and HTTP/3
nav: HTTPS and HTTP/3
description: Add a certificate, send visitors from HTTP to HTTPS, renew without downtime, and turn on HTTP/3.
---
## Turn on HTTPS {#enable}

You need a certificate file with the full chain and its private key, both in PEM format.

```toml hamster.toml
[server]
listen = "0.0.0.0:80"

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/fullchain.pem"
key = "/etc/hamster-wheel/tls/privkey.pem"
names = ["example.com", "www.example.com"]
default = true

[[hosts]]
name = "example.com"
aliases = ["www.example.com"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
```

The names in `names` must be in the certificate, and each one you serve must also be a host `name` or alias. A certificate for `*.example.com` may be listed as `"*.example.com"`, but hosts are still written out one by one.

The server refuses to start with an expired certificate or with a key that does not match, and says which file is wrong.

## Send HTTP visitors to HTTPS {#redirect}

`redirect_cleartext = true` answers every HTTP request with a permanent redirect to the same address over HTTPS. It uses the port in `[server.tls]`. Behind Docker or a router, keep that port the same outside.

If a load balancer in front of the server handles HTTPS and forwards plain HTTP, leave this setting off and let the load balancer redirect. Otherwise every request is redirected forever.

## Free certificates with Let's Encrypt {#lets-encrypt}

Hamster Wheel does not request certificates itself. [Certbot](https://certbot.eff.org) does it well next to it. On Linux:

**1. Start with HTTP only**, serving your site on port 80. The domain must already point to this server.

**2. Request the certificate.** `-w` is your site's `root` folder:

```sh
sudo certbot certonly --webroot -w /srv/www/public -d example.com -d www.example.com
```

**3. Copy it for the service.** Certbot's own folder is readable by root only. Save this as `/etc/letsencrypt/renewal-hooks/deploy/hamster-wheel.sh`:

```sh /etc/letsencrypt/renewal-hooks/deploy/hamster-wheel.sh
#!/bin/sh
set -e
install -d -m 0750 -g hamster-wheel /etc/hamster-wheel/tls
install -m 0640 -g hamster-wheel /etc/letsencrypt/live/example.com/fullchain.pem /etc/hamster-wheel/tls/fullchain.pem
install -m 0640 -g hamster-wheel /etc/letsencrypt/live/example.com/privkey.pem /etc/hamster-wheel/tls/privkey.pem
systemctl kill -s HUP --kill-whom=main hamster-wheel || true
```

```sh
sudo chmod +x /etc/letsencrypt/renewal-hooks/deploy/hamster-wheel.sh
sudo /etc/letsencrypt/renewal-hooks/deploy/hamster-wheel.sh
```

**4. Add the HTTPS part** shown above to `hamster.toml`, then restart: `sudo systemctl restart hamster-wheel`.

Certbot renews by itself, and the script then copies the new files and loads them without closing connections. Renewal keeps working with `redirect_cleartext` on, because Let's Encrypt follows the redirect.

## Load a renewed certificate {#renew}

Replace the files at the same paths, then:

| System | Command |
| --- | --- |
| Linux service | `sudo systemctl kill -s HUP --kill-whom=main hamster-wheel` |
| Docker | `docker kill -s HUP hamster-wheel` |
| Windows | `.\hamster-wheel.exe --config hamster.toml --control reload-certificates` |

If a new file is damaged, the old certificate stays in use and the log says why.

## Several certificates {#several}

Repeat the block for each one. The server picks by the name the browser asks for:

```toml
[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/shop.pem"
key = "/etc/hamster-wheel/tls/shop.key"
names = ["shop.example.com"]

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/blog.pem"
key = "/etc/hamster-wheel/tls/blog.key"
names = ["blog.example.com"]
```

## HTTP/2 and HTTP/3 {#http3}

HTTP/2 is on by default with HTTPS. HTTP/3 is off by default, because one of the libraries it depends on is still young. To turn it on:

```toml
[server.tls]
listen = "0.0.0.0:443"
http3 = true
```

HTTP/3 uses UDP, so open **UDP port 443** in the firewall as well as TCP. Browsers learn about it from the first response and switch by themselves; if UDP is blocked, they stay on HTTP/2.

## Stricter settings {#strict}

`min_version = "1.3"` refuses TLS 1.2, which cuts off some old devices. To accept only clients that hold a certificate from you, as for an internal API, use `[server.tls.client_auth]`. Both are described in [TLS options](gh:doc/TLS_OPTIONS.md).

## Test it {#test}

```sh
curl -I https://example.com
curl -I http://example.com
```

The first should answer `200`, the second `308` with a `Location` that starts with `https://`. A `421 Misdirected Request` means the name you asked for is not in the certificate's `names`.
