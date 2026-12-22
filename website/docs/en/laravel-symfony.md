title: Laravel, Symfony and PSR-15
nav: Laravel and Symfony
description: Keep your PHP application loaded between requests, so each one skips the startup work.
---
## How it works {#how}

Traditional PHP loads the whole framework again for every request. With `php_worker`, Hamster Wheel starts a few PHP processes, called workers. Each loads your application once, then answers one request after another.

Because the application stays loaded, code must not keep data from one visitor in static variables or singletons. For applications that call `header()` or read `$_POST` directly, such as WordPress, use [PHP-FPM](docs:php-fpm) instead.

## Laravel {#laravel}

Install [Laravel Octane](https://laravel.com/docs/octane) 2 in your application. Hamster Wheel uses its code for keeping requests apart; you do not need to choose or start an Octane server.

```sh
cd /var/www/app
composer require laravel/octane:^2
php artisan optimize
```

```toml hamster.toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

# Built CSS and JavaScript, served without PHP
[[hosts.locations]]
path = "/build"
handler = "static"
root = "/var/www/app/public"

[[hosts.locations]]
path = "/favicon.ico"
handler = "static"
root = "/var/www/app/public"

# Everything else goes to Laravel
[[hosts.locations]]
path = "/"
handler = "php_worker"
compress = ["zstd", "br", "gzip"]

[hosts.locations.php]
executable = "/usr/bin/php"
script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
workers = 4
request_timeout = 30
startup_timeout = 30
max_requests = 10000

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/app"
```

On Windows, use `executable = "C:/php/8.5/php.exe"`, `script = "C:/hamster/php-worker/laravel_worker.php"` and your own application paths.

**Files in `public`.** Requests under `/` go to Laravel, which does not send files. Give each public folder or file its own `static` location, as for `/build` above. Note that `root` is `public`, not `public/build`.

**Uploaded files.** `php artisan storage:link` makes a link that leads out of `public`, and the server refuses to follow it. Store public files in a real folder instead: in `config/filesystems.php`, set the `public` disk's `root` to `public_path('storage')`, then add a `static` location for `/storage`.

**Writing files.** The user that runs the server must be able to write to `storage` and `bootstrap/cache`. On Linux see [permissions](docs:linux#permissions).

## Symfony {#symfony}

Prepare the application for production first. The cache must be ready before the workers start.

```sh
composer install --no-dev --optimize-autoloader
APP_ENV=prod php bin/console cache:warmup
```

```toml
[[hosts.locations]]
path = "/assets"
handler = "static"
root = "/var/www/app/public"

[[hosts.locations]]
path = "/"
handler = "php_worker"

[hosts.locations.php]
executable = "/usr/bin/php"
script = "/usr/share/hamster-wheel/php-worker/symfony_worker.php"
workers = 4
request_timeout = 30
startup_timeout = 30

[hosts.locations.php.env]
HAMSTER_SYMFONY_PATH = "/var/www/app"
APP_ENV = "prod"
```

If your kernel class is not `App\Kernel`, name it in `HAMSTER_SYMFONY_KERNEL`.

## Slim and other PSR-15 applications {#psr15}

Use `psr15_worker.php` and set `HAMSTER_PSR15_ENTRY` to a small PHP file that builds your application and returns it without running it:

```php worker-entry.php
<?php
require __DIR__ . '/vendor/autoload.php';

$app = Slim\Factory\AppFactory::create();
(require __DIR__ . '/app/routes.php')($app);

return [
    'handler' => $app,
    'request_factory' => new Slim\Psr7\Factory\ServerRequestFactory(),
    'stream_factory' => new Slim\Psr7\Factory\StreamFactory(),
    'uploaded_file_factory' => new Slim\Psr7\Factory\UploadedFileFactory(),
];
```

## How many workers {#workers}

One worker handles one request at a time. Start with one per processor core. If your application mostly waits for a database or another service, try more. Each worker holds its own copy of the application in memory, often 100 MB or more for Laravel.

When all are busy, requests wait in a queue: `queue_capacity`, eight per worker by default. When the queue is full, visitors get `503`.

## Useful settings {#settings}

These go in `[hosts.locations.php]`:

| Setting | Default | Use it to |
| --- | --- | --- |
| `request_timeout` | 5 seconds | Stop a request that takes too long. The visitor gets `504` |
| `startup_timeout` | 5 seconds | Allow a slow first start. Use 30 or more for Laravel |
| `max_requests` | never | Replace a worker after this many requests, against slow memory leaks |
| `max_worker_memory` | never | Replace a worker that uses more than this many bytes |
| `max_request_body` | 1 MiB | Accept larger requests, up to 6 MiB |
| `prefork` | off | Linux only: share memory between workers. Needs PHP's `pcntl` extension |

A worker is replaced only between requests. If one crashes, a new one takes its place and the others keep working.

## Uploads larger than 6 MB {#uploads}

A request to a PHP worker can be at most 6 MiB. For larger files, upload straight to object storage such as S3, or handle that one path with [PHP-FPM](docs:php-fpm), which has no such limit.

## Live updates and large downloads {#streaming}

Streamed responses work as usual: `response()->stream()` and `response()->eventStream()` in Laravel, `StreamedResponse` in Symfony. Each stream keeps one worker busy until it ends. A stream that sends nothing for `request_timeout` seconds is cut, so send a comment line now and then.

To send large files without tying up a worker, set the folder they are in:

```toml
sendfile_root = "/var/www/app/storage/app"
```

Then call `Symfony\Component\HttpFoundation\BinaryFileResponse::trustXSendfileTypeHeader()` once, for example in a service provider's `boot` method. `response()->download()` then hands the file to the server.

## After you deploy new code {#deploy}

Workers keep the code they loaded, so restart the server after each deployment:

```sh
php artisan optimize
sudo systemctl restart hamster-wheel
```

A configuration reload does not restart workers. On a single server a restart means a short pause while workers start.

## See PHP errors {#errors}

Your framework's own log works as always. Anything PHP writes to its error output appears in the [server log](docs:operations#logs). Do not `echo` for debugging: with workers it does not reach the page.
