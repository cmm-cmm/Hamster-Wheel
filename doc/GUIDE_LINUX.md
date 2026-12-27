# Hướng dẫn chi tiết triển khai Hamster Wheel trên Linux

Tài liệu hướng dẫn từng bước triển khai và vận hành **Hamster Wheel v1.2.2** (sản phẩm của [KonexForge](https://konexforge.com)) trên Linux từ gói **`.deb`** (Debian 12+, Ubuntu 22.04+) và gói **`.tar.gz`** (mọi bản phân phối Linux glibc >= 2.34).

---

## 1. Chọn gói cài đặt & xác minh SHA-256

| Bản phân phối | Gói khuyến nghị | Tương thích glibc |
| --- | --- | --- |
| Debian 12+, Ubuntu 22.04+ / 24.04+ | `hamster-wheel_1.2.2-1_amd64.deb` | `libc6 >= 2.34` (tích hợp sẵn user, conffile 0640 & systemd unit) |
| Fedora, RHEL, Rocky, AlmaLinux, Arch, Alpine glibc, cài không cần root | `hamster-wheel-1.2.2-linux-x86_64.tar.gz` | `libc6 >= 2.34` (giải nén chạy ngay từ thư mục bất kỳ) |

Kiểm tra toàn vẹn trước khi cài:
```sh
sha256sum -c hamster-wheel_1.2.2-1_amd64.deb.sha256
# hoặc:
sha256sum -c hamster-wheel-1.2.2-linux-x86_64.tar.gz.sha256
```

---

## 2. Cài đặt

### 2.1. Cài bằng `.deb` (Debian / Ubuntu)

```sh
sudo dpkg -i hamster-wheel_1.2.2-1_amd64.deb
```

Kiểm tra metadata gói (tùy chọn):
```sh
dpkg-deb -I hamster-wheel_1.2.2-1_amd64.deb
```

Gói `.deb` tự động:
- Tạo user/group hệ thống `hamster-wheel` (không có home, `/usr/sbin/nologin`).
- Cài đặt các đường dẫn chuẩn:
  - `/usr/bin/hamster-wheel` — binary chính
  - `/etc/hamster-wheel/hamster.toml` — file cấu hình (`root:hamster-wheel`, quyền `0640`, là Debian conffile nên khi nâng cấp sẽ giữ nguyên thay đổi của bạn)
  - `/usr/lib/systemd/system/hamster-wheel.service` — systemd unit đã cứng hóa
  - `/usr/share/hamster-wheel/php-worker/` — thư viện giao thức & adapter PHP
  - `/usr/share/hamster-wheel/public/` — trang tĩnh mặc định
  - `/usr/share/doc/hamster-wheel/` — tài liệu, `LICENSE`, `THIRD_PARTY_LICENSES.md`, `copyright`, `BUILD`
- **Không tự bật hay khởi động dịch vụ ngay sau `dpkg -i`**, để bạn chỉnh cấu hình trước:

```sh
sudo -u hamster-wheel /usr/bin/hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
sudo systemctl enable --now hamster-wheel
sudo systemctl status hamster-wheel
```

### 2.2. Cài bằng `.tar.gz` (Linux khác hoặc cài vào `/opt`)

```sh
tar xzf hamster-wheel-1.2.2-linux-x86_64.tar.gz
cd hamster-wheel-1.2.2-linux-x86_64

./bin/hamster-wheel --config hamster.toml --validate
./bin/hamster-wheel --config hamster.toml
```

Nếu muốn cài như dịch vụ systemd từ tarball:
1. Tạo user hệ thống: `sudo useradd --system --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin hamster-wheel`
2. Đặt binary vào `/usr/bin/hamster-wheel`, cấu hình vào `/etc/hamster-wheel/hamster.toml` (`chown root:hamster-wheel && chmod 0640`), `php-worker/` vào `/usr/share/hamster-wheel/php-worker/`.
3. Copy `systemd/hamster-wheel.service` vào `/etc/systemd/system/hamster-wheel.service`, chạy `sudo systemctl daemon-reload && sudo systemctl enable --now hamster-wheel`.

---

## 3. Cấu hình Production trên Linux

### 3.1. TLS + HTTP/2 (bật mặc định) + Log xoay vòng + Static nén

```toml
[server]
listen = "0.0.0.0:80"
max_connections = 4096

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true     # HTTP -> HTTPS (308)
min_version = "1.2"           # hoặc "1.3"
# http2 = true                # Mặc định true; đặt false để tắt HTTP/2

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/fullchain.pem"
key = "/etc/hamster-wheel/tls/privkey.pem"
names = ["example.com", "www.example.com"]
default = true

[server.admin]
listen = "127.0.0.1:9090"     # /health, /ready, /metrics — luôn giữ loopback

[server.log]
level = "info"
format = "json"
path = "/var/log/hamster-wheel/server.log"
rotate_bytes = 10485760       # 10 MiB
keep = 4

[server.access_log]
path = "/var/log/hamster-wheel/access.jsonl"
rotate_bytes = 104857600      # 100 MiB
keep = 7

[server.request_id]

[[hosts]]
name = "example.com"
aliases = ["www.example.com"]
deny_paths = ["/.git", "/vendor", "/storage"]
deny_names = [".env", "composer.json", "composer.lock"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "/var/www/example/public"
static_io = "auto"            # Tự động chạy inline trên filesystem local Linux (ext4/xfs/tmpfs/overlayfs)
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000; includeSubDomains"
X-Content-Type-Options = "nosniff"
```

> Lưu ý: systemd unit đi kèm đặt `ProtectSystem=strict`, nên Hamster chỉ được phép ghi vào `/var/log/hamster-wheel` và `/var/lib/hamster-wheel` (trừ khi bạn thêm `ReadWritePaths=` trong override unit cho thư mục `storage/` của ứng dụng PHP).

### 3.2. Persistent PHP Worker với `prefork = true` (Laravel / Symfony / PSR-15)

Cài đặt PHP 8.5.14+ CLI (hoặc bản được distro hỗ trợ và đã cập nhật, có `pcntl` nếu dùng `prefork`):

```toml
[[hosts.locations]]
path = "/build"
handler = "static"
root = "/var/www/app/public"
precompressed = ["br", "gzip"]

[[hosts.locations]]
path = "/"
handler = "php_worker"
compress = ["zstd", "br", "gzip"]

[hosts.locations.php]
executable = "/usr/bin/php"
script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
workers = "auto"              # hai worker mỗi CPU, trong mức bộ nhớ cho phép; không ghi thì chỉ có 1 worker
memory_limit = "256M"         # cho mỗi worker; không ghi thì theo php.ini
prefork = true                # Linux only (cần extension pcntl): boot 1 lần rồi fork worker, tiết kiệm RAM & respawn rất nhanh
request_timeout = 30
startup_timeout = 30
max_requests = 10000
respond_before_cleanup = false  # Đặt true nếu muốn gửi response ngay trước bước cleanup của Octane

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/app"
APP_ENV = "production"
```

Chọn giá trị theo cỡ máy và cách kiểm tra: [`PHP_SIZING.md`](PHP_SIZING.md). Giá trị đang chạy và nơi nó được đặt nằm trong log:

```sh
journalctl -u hamster-wheel -b | grep 'worker pool'
```

**OPcache và JIT:** PHP tắt cả hai với chương trình dòng lệnh, mà worker là chương trình dòng lệnh, kể cả khi PHP-FPM trên cùng máy đang dùng OPcache. Cả hai là tùy chọn được đề xuất, không bắt buộc. Từ bản 1.2.0, thêm vào `[hosts.locations.php]` rồi khởi động lại dịch vụ:

```toml
opcache = "jit"               # hoặc "on": chỉ OPcache, "off": tắt hẳn và không nhắc
```

Với bản 1.1.1 trở về trước, hoặc nếu bạn muốn đặt trong PHP (đổi `8.5` theo bản PHP của bạn):

```sh
printf '%s\n' opcache.enable_cli=1 opcache.jit=tracing opcache.jit_buffer_size=64M \
  | sudo tee /etc/php/8.5/cli/conf.d/hamster.ini
sudo systemctl restart hamster-wheel
```

PHP 8.4 trở xuống cần gói `php8.4-opcache`. Từ bản 1.2.0, máy chủ ghi vào log OPcache và JIT đang bật hay tắt (`journalctl -u hamster-wheel -b | grep OPcache`), và đề xuất bật khi OPcache tắt mà bạn chưa chọn gì; máy chủ vẫn chạy bình thường. JIT cần PHP 8.5.14, 8.4.29, 8.3.38, 8.2.37 hoặc 8.6.1 trở lên (CVE-2026-150691) khi dùng `prefork = true`; với PHP cũ hơn, `opcache = "jit"` chỉ bật OPcache. Khi OPcache bật, sau mỗi lần sửa code hoặc template hãy gửi `SIGUSR2` để thay worker. Mức tăng tốc, bộ nhớ và chi tiết: [`PHP_SIZING.md`](PHP_SIZING.md), mục *OPcache and JIT*.

Muốn đặt bằng biến môi trường thay cho file, thêm `Environment=HAMSTER_PHP_WORKERS=auto HAMSTER_PHP_MEMORY_LIMIT=256M HAMSTER_PHP_OPCACHE=jit` vào `[Service]` trong override unit bên dưới.

Nếu ứng dụng PHP cần ghi vào `/var/www/app/storage`, tạo systemd drop-in override:
```sh
sudo systemctl edit hamster-wheel
```
```ini
[Service]
ReadWritePaths=/var/www/app/storage /var/www/app/bootstrap/cache
```

### 3.3. FastCGI qua PHP-FPM Unix socket (ứng dụng PHP cổ điển)

```toml
[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "/var/www/legacy"

[hosts.locations.fastcgi]
servers = ["unix:/run/php/php8.5-fpm.sock"]
concurrency = 8
index = "index.php"
keep_connections = true
resolve_cache = 1
```

Đảm bảo user `hamster-wheel` có quyền kết nối socket PHP-FPM (ví dụ thêm `hamster-wheel` vào group `www-data` hoặc cấu hình `listen.acl_users = hamster-wheel` trong pool PHP-FPM).

### 3.4. Reverse Proxy + Multi-upstream Failover + WebSocket

```toml
[[hosts.locations]]
path = "/app"
handler = "proxy"

[hosts.locations.proxy]
upstreams = ["http://127.0.0.1:8001", "http://127.0.0.1:8002"]
fail_timeout = 10
preserve_host = true
websocket = true
websocket_idle_timeout = 300
websocket_max_connections = 512

[hosts.locations.proxy.health_check]
path = "/health"
interval = 5
timeout = 2
fails = 2
passes = 2
```

---

## 4. Vận hành systemd, tín hiệu & Log

### 4.1. Bản đồ tín hiệu (Signals)

| Tín hiệu / Lệnh | Hành vi |
| --- | --- |
| `systemctl reload hamster-wheel` (`SIGUSR1`) | **Reload cấu hình transactional** (`hamster.toml`). Nếu file mới lỗi hoặc thay đổi khóa cần restart, thế hệ cũ tiếp tục phục vụ không gián đoạn. |
| `systemctl kill --signal=SIGUSR2 --kill-whom=main hamster-wheel` (`SIGUSR2`) | **Nạp code PHP mới**: thay lần lượt từng PHP worker, không rớt request. Nếu code mới không khởi động được, worker cũ vẫn chạy và log ghi lý do. `systemctl reload` không nạp code PHP mới. Bản 1.0.1 trở về trước sẽ dừng khi nhận `SIGUSR2`. |
| `systemctl kill --signal=SIGHUP --kill-whom=main hamster-wheel` (`SIGHUP`) | **Chỉ reload chứng chỉ TLS** (và CA `client_auth` / `ocsp`), không bao giờ vô tình publish thay đổi chưa xong trong `hamster.toml`. |
| `systemctl stop hamster-wheel` (`SIGTERM`) | Ngừng nhận kết nối mới, gửi HTTP/2 `GOAWAY`, drain kết nối đang chạy, gửi `SHUTDOWN` tới PHP worker rồi thoát sạch exit 0. |

### 4.2. Cứng hóa bảo mật của systemd unit

Unit `/usr/lib/systemd/system/hamster-wheel.service` đã cấu hình sẵn (`systemd-analyze security` đạt `3.2 OK`):
- Chạy dưới user không đặc quyền `hamster-wheel`, chỉ cấp duy nhất `CAP_NET_BIND_SERVICE` để bind cổng 80/443.
- `ExecStartPre` tự chạy `--validate` trước mỗi lần start/restart.
- `KillMode=mixed` + `TimeoutStopSec=90`: chỉ gửi `SIGTERM` cho tiến trình chính Hamster để drain gọn request, sau đó mới dọn sạch cgroup nếu còn tiến trình con kẹt; ngoài systemd, mỗi PHP worker được gắn `PR_SET_PDEATHSIG = SIGKILL`.
- `ProtectSystem=strict`, `PrivateTmp=yes`, `PrivateDevices=yes`, `NoNewPrivileges=yes`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`.
- `MemoryDenyWriteExecute` được tắt có chủ đích để PHP OPcache JIT hoạt động bình thường.

### 4.3. Phân quyền bảo mật tệp tin

```sh
sudo chown -R root:hamster-wheel /etc/hamster-wheel
sudo chmod 0640 /etc/hamster-wheel/hamster.toml
sudo chmod 0750 /etc/hamster-wheel/tls
sudo chmod 0640 /etc/hamster-wheel/tls/privkey.pem
```

> Khi khởi động trên Linux, Hamster tự cảnh báo trong log nếu chạy bằng `root` hoặc nếu private key TLS / `hamster.toml` có `php.env` đang để quyền world-readable (`o+r`).

### 4.4. Xoay vòng log

Khuyến nghị dùng sẵn `rotate_bytes` + `keep` tích hợp của Hamster (xoay vòng nguyên vẹn từng bản ghi JSONL). Nếu hệ thống bắt buộc dùng `logrotate`, **phải dùng `copytruncate`**:

```text
/var/log/hamster-wheel/*.jsonl /var/log/hamster-wheel/*.log {
    daily
    rotate 14
    compress
    delaycompress
    missingok
    notifempty
    copytruncate
}
```

---

## 5. Giám sát, Nâng cấp & Gỡ bỏ

- **Health / Readiness / Metrics:**
  ```sh
  curl -fsS http://127.0.0.1:9090/health    # 200 ok
  curl -fsS http://127.0.0.1:9090/ready     # 200 ready (503 khi đang drain hoặc hết PHP worker sống)
  curl -fsS http://127.0.0.1:9090/metrics   # Prometheus text exposition
  ```
- **Nâng cấp `.deb`:**
  ```sh
  sudo dpkg -i hamster-wheel_1.2.2-1_amd64.deb
  ```
  `postinst` tự giữ nguyên `/etc/hamster-wheel/hamster.toml` đã chỉnh sửa và chạy `systemctl try-restart` (chỉ restart nếu dịch vụ đang chạy; `ExecStartPre --validate` sẽ chặn restart nếu cấu hình không tương thích).
- **Gỡ bỏ sạch:**
  ```sh
  sudo apt-get remove hamster-wheel   # Giữ lại cấu hình & log
  sudo apt-get purge hamster-wheel    # Xóa thêm /var/log/hamster-wheel và /var/lib/hamster-wheel
  ```
