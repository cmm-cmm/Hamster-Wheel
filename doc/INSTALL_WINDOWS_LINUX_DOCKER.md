# Hướng dẫn Cài đặt & Vận hành Hamster Wheel (Windows, Linux, Docker)

Tài liệu này là tổng quan nhanh cho cả 3 nền tảng của **Hamster Wheel v1.1.0** (sản phẩm của [KonexForge](https://konexforge.com)). Hướng dẫn chuyên sâu từng bước cho từng môi trường nằm ở 3 tài liệu riêng:

- **Windows (ZIP `+crt-static`, PHP 8.5 NTS, FastCGI, WinSW Service, `--control`):** [`GUIDE_WINDOWS.md`](GUIDE_WINDOWS.md)
- **Linux (`.deb`, `.tar.gz`, systemd hardening, PHP `prefork`, PHP-FPM Unix socket, signals):** [`GUIDE_LINUX.md`](GUIDE_LINUX.md)
- **Docker (OCI image non-root `uid 10001`, Docker Compose, TLS, ghép `php:8.5-cli` / `php-fpm`):** [`GUIDE_DOCKER.md`](GUIDE_DOCKER.md)

Để xem toàn bộ khóa cấu hình được hỗ trợ, xem [`hamster.reference.toml`](hamster.reference.toml). Để biên dịch từ mã nguồn, xem [`BUILDING.md`](BUILDING.md).

---

## 1. Danh sách gói phân phối & xác minh SHA-256

| Nền tảng | Tên gói | Yêu cầu hệ thống |
| --- | --- | --- |
| **Windows (x86_64)** | `hamster-wheel-1.1.0-windows-x86_64.zip` | Windows 10/11 / Server 2019+ x64. Liên kết tĩnh CRT (`+crt-static`), **không cần cài thêm VC++ Redistributable** |
| **Debian / Ubuntu (x86_64)** | `hamster-wheel_1.1.0-1_amd64.deb` | Debian 12+, Ubuntu 22.04+ (`libc6 >= 2.34`), systemd |
| **Linux khác (x86_64)** | `hamster-wheel-1.1.0-linux-x86_64.tar.gz` | Mọi bản Linux glibc >= 2.34; giải nén là chạy |
| **Docker (linux/amd64)** | `cmmcmm/hamster-wheel:1.1.0` (Docker Hub) / `hamster-wheel-1.1.0-docker-linux-amd64.tar.gz` | Docker / containerd / Podman (chạy non-root `uid 10001`) |

### Xác minh toàn vẹn trước khi cài

**Windows (PowerShell):**
```powershell
Get-FileHash .\hamster-wheel-1.1.0-windows-x86_64.zip -Algorithm SHA256
Get-Content .\hamster-wheel-1.1.0-windows-x86_64.zip.sha256
```

**Linux / macOS:**
```sh
sha256sum -c hamster-wheel_1.1.0-1_amd64.deb.sha256
sha256sum -c hamster-wheel-1.1.0-linux-x86_64.tar.gz.sha256
```

---

## 2. Windows (`hamster-wheel-1.1.0-windows-x86_64.zip`)

### 2.1. Giải nén và chạy nhanh

```powershell
Expand-Archive .\hamster-wheel-1.1.0-windows-x86_64.zip -DestinationPath C:\
cd C:\hamster-wheel-1.1.0-windows-x86_64

# Kiểm tra cấu hình (không mở port, không spawn worker)
.\hamster-wheel.exe --config .\hamster.toml --validate

# Khởi chạy
.\hamster-wheel.exe --config .\hamster.toml
```

Kiểm tra ở cửa sổ khác:
```powershell
curl.exe -i http://127.0.0.1:8080/
curl.exe http://127.0.0.1:9090/ready
curl.exe http://127.0.0.1:9090/metrics
```

- Nhấn `Ctrl+C` để drain kết nối đang phục vụ và dừng sạch.
- Nhấn `Ctrl+Break` (khi chạy trong console) để reload chứng chỉ TLS.

### 2.2. Chạy PHP / Laravel trên Windows

1. Tải bản **PHP 8.5.13+ NTS x64 (VS17)** từ `windows.php.net` (tối thiểu `8.5.12-1` để vá 2 lỗ hổng RCE Core; không dùng bản cũ hơn) và giải nén, ví dụ tại `C:\php\8.5\`.
2. Bổ sung vào `hamster.toml`:

```toml
# Persistent PHP worker (Laravel Octane / Symfony / PSR-15 / worker thuần)
[[hosts.locations]]
path = "/"
handler = "php_worker"
compress = ["zstd", "br", "gzip"]

[hosts.locations.php]
executable = "C:/php/8.5/php.exe"
script = "C:/hamster-wheel-1.1.0-windows-x86_64/php-worker/laravel_worker.php"
workers = 4
queue_capacity = 32
request_timeout = 30
startup_timeout = 30
max_requests = 10000

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "C:/apps/my-laravel-app"
```

- **Chế độ FastCGI (`php-cgi.exe`):** dành cho ứng dụng PHP cổ điển (WordPress, DokuWiki, script dùng `header()`/`$_SESSION`). Xem chi tiết tại [`FASTCGI_V1.md`](FASTCGI_V1.md).
- **Bảo vệ tiến trình con:** trên Windows, Hamster tạo kill-on-close Job Object trước khi spawn PHP worker; khi Hamster dừng hoặc gặp sự cố, toàn bộ worker con được thu hồi tự động.

### 2.3. Điều khiển không cần console & chạy như Windows Service (WinSW)

Khi chạy dưới dạng Windows Service (không có console), bật named-pipe control endpoint trong `hamster.toml`:

```toml
[server.control]
name = "prod-edge"   # chỉ LocalSystem và chủ sở hữu tiến trình được phép kết nối
```

Các lệnh vận hành (an toàn khi đang phục vụ):
```powershell
.\hamster-wheel.exe --config .\hamster.toml --validate
.\hamster-wheel.exe --config .\hamster.toml --control status
.\hamster-wheel.exe --config .\hamster.toml --control reload
.\hamster-wheel.exe --config .\hamster.toml --control reload-certificates
.\hamster-wheel.exe --config .\hamster.toml --control reload-workers   # nạp code PHP mới
.\hamster-wheel.exe --config .\hamster.toml --control stop
```

Thư mục `winsw/` trong gói ZIP chứa sẵn cấu hình mẫu và companion extension WinSW 2.11.0; xem hướng dẫn cài đặt service chi tiết tại [`WINDOWS_OPERATIONS.md`](WINDOWS_OPERATIONS.md).

### 2.4. Nâng cấp & Rollback trên Windows

Trên Windows không thể ghi đè file `.exe` đang chạy, nhưng có thể đổi tên:
```powershell
Rename-Item C:\hamster\hamster-wheel.exe hamster-wheel.exe.old
Copy-Item .\new\hamster-wheel.exe C:\hamster\hamster-wheel.exe
Copy-Item .\new\php-worker\* C:\hamster\php-worker\ -Force
C:\hamster\hamster-wheel.exe --config C:\hamster\hamster.toml --validate
# Nếu --validate trả về exit 0 -> stop bản cũ và start bản mới
```

---

## 3. Linux (`.deb` và `.tar.gz`)

### 3.1. Cài trên Debian / Ubuntu bằng `.deb`

```sh
sudo dpkg -i hamster-wheel_1.1.0-1_amd64.deb
```

Gói `.deb` cài đặt sẵn:
- Binary: `/usr/bin/hamster-wheel`
- Cấu hình (conffile, quyền `root:hamster-wheel 0640`): `/etc/hamster-wheel/hamster.toml`
- Thư viện PHP worker & adapters: `/usr/share/hamster-wheel/php-worker/`
- Systemd unit đã cứng hóa (`NoNewPrivileges`, `ProtectSystem=strict`, `CAP_NET_BIND_SERVICE`, `KillMode=mixed`): `/usr/lib/systemd/system/hamster-wheel.service`
- Thư mục log & state: `/var/log/hamster-wheel`, `/var/lib/hamster-wheel`

Kiểm tra cấu hình và bật dịch vụ:
```sh
sudo -u hamster-wheel /usr/bin/hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
sudo systemctl enable --now hamster-wheel
sudo systemctl status hamster-wheel
curl -i http://127.0.0.1:8080/
curl http://127.0.0.1:9090/ready
```

Vận hành không gián đoạn (zero-downtime reload):
```sh
# 1. Luôn kiểm tra cấu hình trước khi reload
sudo -u hamster-wheel /usr/bin/hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate

# 2. Reload cấu hình (gửi SIGUSR1)
sudo systemctl reload hamster-wheel

# 3. Reload riêng chứng chỉ TLS (gửi SIGHUP)
sudo systemctl kill --signal=SIGHUP --kill-whom=main hamster-wheel

# 4. Nạp code PHP mới (gửi SIGUSR2; reload ở bước 2 không làm việc này)
sudo systemctl kill --signal=SIGUSR2 --kill-whom=main hamster-wheel

# 5. Xem log
journalctl -u hamster-wheel -f
```

### 3.2. Cài trên các bản Linux khác bằng `.tar.gz`

```sh
tar xzf hamster-wheel-1.1.0-linux-x86_64.tar.gz
cd hamster-wheel-1.1.0-linux-x86_64

./bin/hamster-wheel --config hamster.toml --validate
./bin/hamster-wheel --config hamster.toml
```

File unit mẫu nằm sẵn tại `systemd/hamster-wheel.service` (chỉnh lại đường dẫn nếu đặt ngoài `/usr/bin`).

### 3.3. Cấu hình PHP Worker (`prefork`) hoặc PHP-FPM trên Linux

- **Persistent PHP Worker (khuyên dùng cho Laravel / Symfony / PSR-15):**
  ```toml
  [hosts.locations.php]
  executable = "/usr/bin/php"
  script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
  workers = "auto"       # hai worker mỗi CPU, trong mức bộ nhớ cho phép; không ghi thì chỉ có 1
  memory_limit = "256M"  # cho mỗi worker
  prefork = true         # Chỉ trên Linux (cần pcntl): boot 1 lần rồi fork các worker
  max_requests = 10000
  ```
- **FastCGI qua PHP-FPM Unix socket (cho ứng dụng PHP cổ điển):**
  ```toml
  [[hosts.locations]]
  path = "/"
  handler = "fastcgi"
  root = "/var/www/site"

  [hosts.locations.fastcgi]
  servers = ["unix:/run/php/php8.5-fpm.sock"]
  concurrency = 8
  ```

> **Lưu ý quyền file trên Linux:** Đặt quyền `0600` hoặc `0640` (`root:hamster-wheel`) cho private key TLS và file `hamster.toml` có chứa `[hosts.locations.php.env]`. Hamster sẽ cảnh báo lúc khởi động nếu phát hiện quyền world-readable (`o+r`) hoặc chạy trực tiếp bằng `root`.

---

## 4. Docker

### 4.1. Nạp image hoặc tự build

**Nạp từ file đóng gói offline:**
```sh
docker load -i hamster-wheel-1.1.0-docker-linux-amd64.tar.gz
```

**Hoặc build trực tiếp từ mã nguồn:**
```sh
docker build -f packaging/docker/Dockerfile -t hamster-wheel:1.1.0 \
  --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" .
```

### 4.2. Chạy nhanh

```sh
# Kiểm tra cấu hình mặc định trong image
docker run --rm hamster-wheel:1.1.0 --config /etc/hamster-wheel/hamster.toml --validate

# Khởi chạy (dùng --init để quản lý tiến trình sạch, dừng êm qua SIGTERM)
docker run -d --init --name hamster -p 8080:8080 hamster-wheel:1.1.0
curl -i http://127.0.0.1:8080/

# Dừng gọn (cho thời gian drain phù hợp timeout request của bạn)
docker stop -t 30 hamster && docker rm hamster
```

### 4.3. Gắn cấu hình, TLS và thư mục web riêng

Lưu ý: bên trong container phải lắng nghe `0.0.0.0:8080` / `0.0.0.0:8443` (không dùng `127.0.0.1`), và **chỉ publish cổng admin `9090` trên mạng nội bộ tin cậy** vì `/metrics` không có xác thực.

```sh
docker run -d --init --name hamster \
  -p 80:8080 -p 443:8443 \
  -v "$PWD/hamster.toml:/etc/hamster-wheel/hamster.toml:ro" \
  -v "$PWD/public:/srv/public:ro" \
  -v "$PWD/certs:/etc/hamster-wheel/tls:ro" \
  hamster-wheel:1.1.0
```

Reload cấu hình không cần khởi động lại container:
```sh
docker kill --signal=SIGUSR1 hamster   # Reload hamster.toml
docker kill --signal=SIGHUP  hamster   # Reload chứng chỉ TLS
docker kill --signal=SIGUSR2 hamster   # Nạp code PHP mới được mount từ host
```

### 4.4. Ghép Hamster Wheel với image PHP chính thức (`php:8.5-cli-bookworm`)

Image mặc định không nhúng PHP để giữ kích thước nhỏ và tách biệt chu kỳ cập nhật PHP. Để chạy ứng dụng PHP/Laravel trong một container gọn nhẹ (số worker và bộ nhớ đặt bằng `-e HAMSTER_PHP_WORKERS=auto -e HAMSTER_PHP_MEMORY_LIMIT=256M`, xem [`GUIDE_DOCKER.md`](GUIDE_DOCKER.md) mục 5):

```dockerfile
FROM hamster-wheel:1.1.0 AS hamster

FROM php:8.5-cli-bookworm
COPY --from=hamster /usr/bin/hamster-wheel /usr/bin/hamster-wheel
COPY --from=hamster /usr/share/hamster-wheel/php-worker /usr/share/hamster-wheel/php-worker
COPY --from=hamster /usr/share/doc/hamster-wheel /usr/share/doc/hamster-wheel

# OPcache và JIT: PHP tắt cả hai với worker nếu không có dòng này. JIT cần PHP 8.5.14 trở lên
RUN printf 'opcache.enable_cli=1\nopcache.jit=tracing\n' \
  > "$PHP_INI_DIR/conf.d/hamster.ini"

RUN groupadd --system --gid 10001 hamster-wheel \
 && useradd --system --uid 10001 --gid hamster-wheel --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin hamster-wheel

WORKDIR /var/www/app
COPY --chown=hamster-wheel:hamster-wheel . /var/www/app
COPY hamster.toml /etc/hamster-wheel/hamster.toml

USER hamster-wheel
EXPOSE 8080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/hamster-wheel"]
CMD ["--config", "/etc/hamster-wheel/hamster.toml"]
```

---

## 5. Mẫu cấu hình Production TLS + HTTP/2 + Nén + Log + Proxy/WebSocket

HTTP/2 được **bật mặc định** khi cấu hình `[server.tls]` (có thể tắt bằng `http2 = false`):

```toml
[server]
listen = "0.0.0.0:80"
max_connections = 2048

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true     # Tự chuyển hướng HTTP -> HTTPS (308)
min_version = "1.2"           # hoặc "1.3"

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/fullchain.pem"
key = "/etc/hamster-wheel/tls/privkey.pem"
names = ["example.com", "www.example.com"]
default = true

[server.admin]
listen = "127.0.0.1:9090"     # /health, /ready, /metrics (giữ loopback)

[server.log]
level = "info"
format = "json"
path = "/var/log/hamster-wheel/server.log"
rotate_bytes = 10485760
keep = 4

[server.access_log]
path = "/var/log/hamster-wheel/access.jsonl"
rotate_bytes = 104857600
keep = 7

[server.request_id]

[[hosts]]
name = "example.com"
aliases = ["www.example.com"]
deny_paths = ["/vendor", "/storage", "/.git"]
deny_names = [".env", "composer.json", "composer.lock"]

[[hosts.locations]]
path = "/ws"
handler = "proxy"

[hosts.locations.proxy]
upstream = "http://127.0.0.1:8081"
websocket = true
websocket_idle_timeout = 300
websocket_max_connections = 512

[[hosts.locations]]
path = "/"
handler = "static"
root = "/var/www/public"
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000; includeSubDomains"
X-Content-Type-Options = "nosniff"
```

---

## 6. Tài liệu chuyên sâu liên quan

- Toàn bộ khóa cấu hình: [`hamster.reference.toml`](hamster.reference.toml) và [`CONFIGURATION.md`](CONFIGURATION.md)
- Triển khai & vận hành chi tiết: [`DEPLOYMENT.md`](DEPLOYMENT.md), [`WINDOWS_OPERATIONS.md`](WINDOWS_OPERATIONS.md), [`LINUX_PACKAGING.md`](LINUX_PACKAGING.md)
- PHP Worker, Laravel Octane & FastCGI: [`PHP_WORKER.md`](PHP_WORKER.md), [`LARAVEL_WORKER_0_4.md`](LARAVEL_WORKER_0_4.md), [`FASTCGI_V1.md`](FASTCGI_V1.md)
- Bảo mật, nâng cấp & rollback: [`SECURITY_REVIEW_0_9.md`](SECURITY_REVIEW_0_9.md), [`PACKAGING_UPGRADE_ROLLBACK.md`](PACKAGING_UPGRADE_ROLLBACK.md)
