title: Quick start
nav: Quick start
description: Get a page on screen in a few minutes, then replace it with your own site.
---
## 1. Start the server {#start}

Pick one. Each serves a welcome page on port 8080.

### Windows {#start-windows}

In PowerShell:

```powershell
Invoke-WebRequest https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel-{{VERSION}}-windows-x86_64.zip -OutFile hamster-wheel.zip
Expand-Archive hamster-wheel.zip -DestinationPath C:\
cd C:\hamster-wheel-{{VERSION}}-windows-x86_64
.\hamster-wheel.exe --config hamster.toml
```

### Linux {#start-linux}

```sh
curl -LO https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}/hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz
tar xzf hamster-wheel-{{VERSION}}-linux-x86_64.tar.gz
cd hamster-wheel-{{VERSION}}-linux-x86_64
./bin/hamster-wheel --config hamster.toml
```

### Docker {#start-docker}

```sh
docker run --rm --init -p 8080:8080 cmmcmm/hamster-wheel:{{VERSION}}
```

Now open <http://localhost:8080>. To stop the server, press `Ctrl+C`.

## 2. Serve your own files {#your-files}

Make a folder with an `index.html` in it, for example `my-site/public/index.html`. Next to `public`, create `my-site/hamster.toml`:

```toml my-site/hamster.toml
[server]
listen = "127.0.0.1:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "public"
```

This says: listen on port 8080 of this computer, answer requests for `localhost`, and serve everything from the `public` folder. A relative folder such as `public` is looked up next to `hamster.toml`.

## 3. Check the file, then run {#check}

```sh
hamster-wheel --config my-site/hamster.toml --validate
hamster-wheel --config my-site/hamster.toml
```

Write the path to the program if it is not installed system-wide: `.\hamster-wheel.exe` on Windows, `./bin/hamster-wheel` from the Linux archive.

`--validate` reads the file and starts nothing. When all is well, the first line is:

```text
configuration=ok
```

When something is wrong, it names the exact place. Here the `root` folder does not exist:

```text
hamster-wheel: failed to compile configuration: hosts[0] ("localhost").locations[0].root /srv/my-site/nope cannot be canonicalized: No such file or directory (os error 2)
```

`hosts[0]` is the first host and `locations[0]` its first location; counting starts at zero.

> **Tip:** run `--validate` after every change. It is safe while the server is running.

## 4. Let others reach it {#public}

`127.0.0.1` accepts connections from this computer only. To accept them from the network, listen on every address and add the name people will type:

```toml
[server]
listen = "0.0.0.0:80"

[[hosts]]
name = "example.com"
aliases = ["www.example.com"]
```

A request for a name that is not listed gets `404 Not Found`. This is the most common surprise in a first setup.

## Next steps {#next}

- Install it properly, so it starts with the machine: [Windows](docs:windows), [Linux](docs:linux) or [Docker](docs:docker).
- Turn on [HTTPS](docs:https).
- Run a [Laravel or Symfony application](docs:laravel-symfony) or [classic PHP](docs:php-fpm).
