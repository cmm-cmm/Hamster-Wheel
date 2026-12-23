title: Install on Windows
nav: Windows
description: Run Hamster Wheel on Windows 10, Windows 11 or Windows Server 2019 and later, add PHP, and start it with the machine.
---
## Download and unpack {#install}

You need 64-bit Windows. There is no installer, and no Visual C++ runtime to add.

```powershell
$url = "https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v{{VERSION}}"
Invoke-WebRequest "$url/hamster-wheel-{{VERSION}}-windows-x86_64.zip" -OutFile hamster-wheel.zip
Invoke-WebRequest "$url/hamster-wheel-{{VERSION}}-windows-x86_64.zip.sha256" -OutFile hamster-wheel.zip.sha256

# Should print True
(Get-FileHash hamster-wheel.zip).Hash -eq (Get-Content hamster-wheel.zip.sha256).Split()[0]

Expand-Archive hamster-wheel.zip -DestinationPath C:\
Rename-Item C:\hamster-wheel-{{VERSION}}-windows-x86_64 C:\hamster
```

The rest of this page assumes `C:\hamster`. It holds:

| Item | What it is |
| --- | --- |
| `hamster-wheel.exe` | The server |
| `hamster.toml` | A starter configuration |
| `public\` | The welcome page |
| `php-worker\` | Scripts that run Laravel, Symfony and PSR-15 applications |
| `winsw\` | Files for running as a Windows service |

## Run it {#run}

```powershell
cd C:\hamster
.\hamster-wheel.exe --config hamster.toml --validate
.\hamster-wheel.exe --config hamster.toml
```

Open <http://localhost:8080>. Press `Ctrl+C` to stop: requests in progress finish first.

In `hamster.toml`, write Windows paths with forward slashes: `root = "C:/sites/shop/public"`. A single backslash has a special meaning in this format.

## Add PHP {#php}

You need this only for PHP applications.

1. Download **PHP 8.5, x64, Non Thread Safe** from [windows.php.net](https://windows.php.net/download/), version 8.5.12 or later. Do not use the Thread Safe build.
2. Unpack it, for example to `C:\php\8.5`.
3. Copy `php.ini-production` to `php.ini` and turn on the extensions your application needs. Recommended: `opcache.enable_cli=1`, since workers run [without OPcache](docs:php-workers#opcache) otherwise.
4. Check it: `C:\php\8.5\php.exe -v` should print the version and `NTS`.

Then follow [Laravel and Symfony](docs:laravel-symfony), or [classic PHP](docs:php-fpm#windows) for WordPress and similar applications.

## Control a running server {#control}

Give the server a control name, and you can manage it from another window:

```toml hamster.toml
[server.control]
name = "main"
```

```powershell
.\hamster-wheel.exe --config hamster.toml --control status
.\hamster-wheel.exe --config hamster.toml --control reload
.\hamster-wheel.exe --config hamster.toml --control reload-workers
.\hamster-wheel.exe --config hamster.toml --control reload-certificates
.\hamster-wheel.exe --config hamster.toml --control stop
```

Run these from the same Windows account as the server. Another account, even an administrator, gets `Access is denied`. [Operations](docs:operations) explains what a reload can change. `reload-workers` loads [new PHP code](docs:laravel-symfony#deploy).

## Start with Windows {#service}

The `winsw` folder has a template for running Hamster Wheel as a Windows service with [WinSW](https://github.com/winsw/winsw) 2.11.0. The template takes care of stopping cleanly, so PHP requests are not cut off.

It needs a small helper built on your machine, a separate low-privilege account and a few permissions. Follow the steps in the [Windows operations guide](gh:doc/WINDOWS_OPERATIONS.md), section "WinSW deployment". Keep `[server.control]` in your configuration: the service uses it to stop the server.

## Protect your files and ports {#security}

- Open only ports 80 and 443 in Windows Firewall. Keep the admin port, 9090, closed to the network.
- Let only the service account and administrators read `hamster.toml` and your private key:

```powershell
icacls C:\hamster\hamster.toml /inheritance:r /grant:r "SYSTEM:(F)" "Administrators:(F)" "NT AUTHORITY\LocalService:(R)"
icacls C:\hamster\certs\privkey.pem /inheritance:r /grant:r "SYSTEM:(F)" "Administrators:(F)" "NT AUTHORITY\LocalService:(R)"
```

Replace `NT AUTHORITY\LocalService` with the account that runs the server.

## Upgrade {#upgrade}

1. Unpack the new version into another folder, such as `C:\hamster-new`.
2. Check your configuration with the new program: `C:\hamster-new\hamster-wheel.exe --config C:\hamster\hamster.toml --validate`.
3. Stop the server.
4. Keep copies of the old `hamster-wheel.exe` and `php-worker`, then replace both with the new ones. They must come from the same version.
5. Start the server.

To go back, stop the server and restore the two copies.
