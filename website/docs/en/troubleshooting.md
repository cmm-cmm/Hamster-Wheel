title: Troubleshooting
nav: Troubleshooting
description: Find the message or status code you see, and what to do about it.
---
## First steps {#first}

1. Run `--validate`. Most problems are found there, with the place in the file.
2. Read the server's messages: the window it runs in, `journalctl -u hamster-wheel -n 50` on Linux, or `docker logs hamster-wheel`.
3. Ask the server directly, without the browser's cache: `curl -i http://127.0.0.1:8080/`.

Error answers are short texts, such as `PHP Worker Queue Full`. Look for that text below.

## The server does not start {#start}

| Message | What to do |
| --- | --- |
| `cannot listen on ...: Address already in use` | Another program has the port, often IIS, Apache, nginx or an earlier copy. Find it with `sudo ss -ltnp` on Linux or `netstat -ano` on Windows, or use another port |
| `cannot listen on ...: Permission denied` | Ports below 1024 need extra rights on Linux. Use the systemd service, or a port such as 8080 |
| `root ... cannot be canonicalized` | The folder does not exist, or the user running the server cannot open it |
| `unknown field` | A setting is misspelled or in the wrong section. Compare with the [reference](gh:doc/hamster.reference.toml) |
| `is not a valid hostname` | Host names cannot contain `*`, a port or `http://` |
| It works by hand but not as a Linux service | The site is under `/home`, or not readable by the user `hamster-wheel`. See [permissions](docs:linux#permissions) |
| A PHP application does not become ready | See [below](#php) |

## The page cannot be reached {#unreachable}

- **From another computer:** `listen` must be `0.0.0.0:...`, not `127.0.0.1:...`, and the firewall must allow the port.
- **In Docker:** the same, and the port must be published with `-p`.
- **HTTPS redirects to a strange port:** use the same port inside and outside the container. See [Docker](docs:docker#https).

## 404 Not Found {#404}

- **On every page, with the text `Unknown Host`:** the name in the address bar is not a host `name` or alias. Add it, or the IP address, to `aliases`, or put `default = true` on the host that should answer any name.
- **CSS, JavaScript or images only:** `root` probably repeats the location's `path`. See [how a URL becomes a file](docs:static-files#mapping). With Laravel, each public folder also needs [its own location](docs:laravel-symfony#laravel).
- **Only some addresses of a single-page application:** see [single-page applications](docs:static-files#spa).
- **One file:** its name starts with a dot, or `deny_paths` or `deny_names` covers it.

## Other status codes {#status}

| Status and text | Meaning and remedy |
| --- | --- |
| `400 Bad Request` | The request is malformed, or has no valid host name |
| `403 Forbidden` | The path leads outside `root`, often through a symbolic link, or the file is not readable |
| `405 Method Not Allowed` | A form was sent to a `static` location, which only serves files |
| `411 Length Required` | The client sent an upload to `fastcgi` without its length |
| `413 Payload Too Large` | The request is larger than `max_request_body` of the PHP workers. See [uploads](docs:laravel-symfony#uploads) |
| `421 Misdirected Request` | The name is not in the certificate's `names`. See [HTTPS](docs:https) |
| `500` from your application | Look in the application's own log |
| `502 PHP Worker Error` or `PHP Worker Unavailable` | PHP crashed or ended during the request, or needed more than [`memory_limit`](docs:laravel-symfony#workers). The server log has PHP's message |
| `502 FastCGI Unavailable` | PHP-FPM is not running, or its socket cannot be opened. See [PHP-FPM](docs:php-fpm#linux) |
| `502 Bad Gateway` | The service behind `proxy` is not running or closed the connection |
| `503 PHP Worker Queue Full` | More requests than the workers can handle. Find slow pages, then add [workers](docs:laravel-symfony#workers) |
| `503 FastCGI Busy` | Every PHP-FPM place is taken. Raise `concurrency` together with `pm.max_children` |
| `503 Request Body Memory Budget` | Too many large uploads at once. Raise `max_body_memory` if there is memory to spare |
| `504 PHP Worker Execution Timeout` | A page took longer than `request_timeout`. The default is only 5 seconds |
| `504 Upstream Response Timeout` | The service did not answer in time. Raise `response_header_timeout` |

## PHP workers do not start {#php}

- **Test PHP itself:** run the `executable` from your configuration with `-v`.
- **It takes too long:** raise `startup_timeout` to 30 or 60. The first start after a deployment is the slowest, especially on Windows with an antivirus scanner.
- **Laravel:** `laravel/octane` version 2 must be installed, and `HAMSTER_LARAVEL_PATH` must be the folder that contains `artisan`.
- **Symfony:** run `cache:warmup` for the same `APP_ENV`, as a user whose files the server can read.
- **`prefork`:** it needs Linux and PHP's `pcntl` extension. Try without it.
- **`out of memory` in the log:** the container or machine has too little memory for that many workers. Use fewer, or give it more. See [Docker](docs:docker#workers).
- **After an upgrade:** the program and the `php-worker` folder must come from the same version.

## PHP is slow, or only one page loads at a time {#slow}

The server probably runs one worker, which is the default. Look for `worker pool` in the server log: it shows the number of workers, the memory for each and where both came from. Then set [workers and memory](docs:laravel-symfony#workers).

## My change has no effect {#no-effect}

- **PHP code:** workers keep the old code. [Replace them](docs:laravel-symfony#deploy).
- **Configuration:** it needs a reload, and some settings need a [restart](docs:operations#reload). Look for `Configuration reload refused` in the log.
- **CSS or JavaScript:** the browser may hold an old copy. Reload with `Ctrl+Shift+R`.

## Still stuck? {#help}

[Open an issue](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=bug_report.yml) with:

- the output of `hamster-wheel --version`, and your operating system;
- the output of `--validate`;
- the part of `hamster.toml` that matters, **without passwords, keys and tokens**;
- what you did, what you expected and what happened, with the log lines from that moment.
