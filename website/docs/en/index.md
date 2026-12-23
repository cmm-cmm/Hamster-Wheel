title: Hamster Wheel documentation
nav: Overview
description: How to install Hamster Wheel, put a website or PHP application on it, and keep it running.
---
Hamster Wheel is a web server for Windows and Linux. One program serves your files, runs your PHP application, handles HTTPS and passes requests to other services. You describe your site in one text file, `hamster.toml`.

New to it? Start with the [quick start](docs:quick-start): it takes a few minutes and needs no configuration.

## What do you want to run? {#choose}

| You have | Use | Guide |
| --- | --- | --- |
| HTML, CSS, images, a built front end | `static` | [Static files](docs:static-files) |
| A Laravel, Symfony or PSR-15 application | `php_worker` | [Laravel and Symfony](docs:laravel-symfony) |
| WordPress, a wiki or other traditional PHP | `fastcgi` | [PHP-FPM and classic PHP](docs:php-fpm) |
| A Node, Go, Python or other HTTP service | `proxy` | [Reverse proxy](docs:reverse-proxy) |

One server can do all of these at once, each under its own domain or path. [Configuration](docs:configuration) explains how they fit together.

With a PHP application, also set the [number of workers and their memory](docs:php-workers): when you set nothing, you get one worker with 128 MB.

## Where do you want to run it? {#platform}

- [Windows](docs:windows): a ZIP file, with nothing else to install.
- [Linux](docs:linux): a `.deb` package for Debian and Ubuntu, or a `.tar.gz` for other distributions.
- [Docker](docs:docker): a ready-made image on Docker Hub.

All builds are for 64-bit Intel and AMD processors (x86-64).

## Good to know before you start {#before-you-start}

- **PHP is not included.** You need it only for PHP applications. Hamster Wheel is tested with PHP 8.3 and 8.5. If you use PHP 8.5, install 8.5.12 or later, which fixes security problems in PHP itself.
- **Certificates are not issued automatically.** Bring your own, or get free ones from Let's Encrypt with Certbot. See [HTTPS](docs:https#lets-encrypt).
- **`.htaccess` files are not read.** Rules from Apache have to be written in `hamster.toml`. See [PHP-FPM and classic PHP](docs:php-fpm#htaccess).

## Get help {#help}

- Something is not working: look in [troubleshooting](docs:troubleshooting) first.
- Every setting, with its default and limits: [hamster.reference.toml](gh:doc/hamster.reference.toml).
- You found a bug or need a feature: [open an issue on GitHub](https://github.com/cmm-cmm/Hamster-Wheel/issues).
- You found a security problem: report it privately, as described in [SECURITY.md](gh:SECURITY.md).
