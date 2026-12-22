title: PHP-FPM and classic PHP
nav: Classic PHP (PHP-FPM)
description: Run WordPress, wikis and other traditional PHP applications through FastCGI, without changing them.
---
Use the `fastcgi` handler for applications written for Apache or nginx with PHP-FPM. PHP runs exactly as they expect, with `$_POST`, `header()`, sessions and file uploads. You start PHP yourself, and Hamster Wheel passes requests to it.

DokuWiki and FlatPress are part of the project's tests. WordPress uses PHP in the same way but has not been tested by the project.

## Linux with PHP-FPM {#linux}

```sh
sudo apt-get install php-fpm php-mysql
ls /run/php/
```

The second command shows the socket's name, such as `php8.3-fpm.sock`. Use it here:

```toml hamster.toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "example.com"

[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "/var/www/site"

[hosts.locations.fastcgi]
servers = ["unix:/run/php/php8.3-fpm.sock"]
index = "index.php"
concurrency = 5
```

Allow the server to use the socket by adding it to the group that owns it, then restart:

```sh
sudo usermod -aG www-data hamster-wheel
sudo systemctl restart hamster-wheel
```

Set `concurrency` to the same number as `pm.max_children` in PHP-FPM's pool file, which is 5 on a new Debian or Ubuntu installation. Its default here is 1, which handles one request at a time.

## Windows with php-cgi {#windows}

`php-cgi.exe` answers one request at a time, so start several, each on its own port:

```powershell
$env:PHP_FCGI_MAX_REQUESTS = '0'
Start-Process -WindowStyle Hidden C:\php\8.5\php-cgi.exe '-b 127.0.0.1:9001'
Start-Process -WindowStyle Hidden C:\php\8.5\php-cgi.exe '-b 127.0.0.1:9002'
```

```toml
[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "C:/sites/wiki"

[hosts.locations.fastcgi]
servers = ["127.0.0.1:9001", "127.0.0.1:9002"]
concurrency = 1
```

Hamster Wheel does not start these processes or restart them if they stop. For a real site, run them as a service too.

## Which file runs {#routing}

1. A path that names a `.php` file runs that file.
2. Another existing file, such as an image, is sent as it is.
3. A folder runs its `index.php`, or sends its `index.html`.
4. Everything else runs the main `index.php`, so "pretty" addresses work without extra rules.

## Moving from Apache: .htaccess {#htaccess}

`.htaccess` files are not read. Most applications use them for two things:

- **Pretty addresses.** Already covered by rule 4 above.
- **Hiding private folders.** You must write these yourself, or the files in them can be downloaded.

```toml
[[hosts]]
name = "wiki.example.com"
deny_paths = ["/data", "/conf", "/inc", "/bin", "/vendor"]
```

This is the list for DokuWiki. For another application, look for `.htaccess` files with `Deny from all` or `Require all denied`, and list their folders. Afterwards, open one of those files in a browser: it should answer `404`.

Folders that visitors upload to should never run PHP. A `static` location never runs or sends `.php` files, so give such a folder one. For WordPress:

```toml
[[hosts.locations]]
path = "/wp-content/uploads"
handler = "static"
root = "/var/www/site"
```

## Uploads and slow pages {#limits}

- Upload size is limited by PHP: raise `upload_max_filesize` and `post_max_size` in `php.ini`.
- `response_timeout` in `[hosts.locations.fastcgi]` is how long PHP may stay silent. The default is 60 seconds.
- For PHP on another machine, use its numeric address, such as `10.0.0.5:9000`. Names are not accepted. Both machines must have the application at the same path.
