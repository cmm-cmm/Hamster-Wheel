# Hướng dẫn chi tiết triển khai Hamster Wheel bằng Docker

Tài liệu hướng dẫn nạp/build image, chạy standalone, chạy với Docker Compose, cấu hình TLS/HTTP/2, reload không gián đoạn và ghép Hamster Wheel v1.0.1 (sản phẩm của [KonexForge](https://konexforge.com)) với PHP 8.5 / Laravel / PHP-FPM trong container.

---

## 1. Thông tin Container Image

- **Base runtime:** `debian:bookworm-slim` (nhẹ, bảo mật, ít bề mặt tấn công).
- **User thực thi:** `hamster-wheel` (`uid 10001`, `gid 10001`, non-root).
- **Cổng mặc định bên trong container:**
  - `8080`: HTTP ứng dụng (được `EXPOSE 8080`)
  - `9090`: Admin listener (`/health`, `/ready`, `/metrics` — **không publish ra host trừ khi mạng nội bộ tin cậy**)
- **Tín hiệu dừng:** `STOPSIGNAL SIGTERM` (drain kết nối & dừng sạch PHP worker).
- **Thành phần bên trong image:**
  - `/usr/bin/hamster-wheel`
  - `/etc/hamster-wheel/hamster.toml`
  - `/usr/share/hamster-wheel/php-worker/` (toàn bộ adapter PHP worker)
  - `/usr/share/hamster-wheel/public/index.html`
  - `/usr/share/doc/hamster-wheel/{LICENSE,THIRD_PARTY_LICENSES.md}`

---

## 2. Kéo, Nạp hoặc Build Image

### Cách A: Kéo trực tiếp từ Docker Hub (Khuyến nghị)

```sh
docker pull cmmcmm/hamster-wheel:1.0.1
# Hoặc bản ổn định mới nhất:
docker pull cmmcmm/hamster-wheel:latest
```

(Mirror trên GitHub Container Registry: `ghcr.io/cmm-cmm/hamster-wheel:1.0.1`.)

### Cách B: Nạp từ gói đóng gói offline

```sh
sha256sum -c hamster-wheel-1.0.1-docker-linux-amd64.tar.gz.sha256
docker load -i hamster-wheel-1.0.1-docker-linux-amd64.tar.gz
docker images hamster-wheel
```

### Cách C: Tự build từ mã nguồn

**Linux / macOS:**
```sh
docker build -f packaging/docker/Dockerfile \
  -t hamster-wheel:1.0.1 \
  --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" \
  .
```

**Windows (PowerShell):**
```powershell
docker build -f packaging/docker/Dockerfile `
  -t hamster-wheel:1.0.1 `
  --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" `
  .
```

Kiểm tra nhãn OCI và cấu hình mặc định:
```sh
docker inspect --format '{{json .Config.Labels}}' hamster-wheel:1.0.1
docker run --rm hamster-wheel:1.0.1 --config /etc/hamster-wheel/hamster.toml --validate
```

---

## 3. Chạy nhanh & vận hành cơ bản

```sh
# Chạy kèm --init để PID 1 dọn tiến trình con sạch và chuyển tiếp tín hiệu đúng chuẩn
docker run -d --init \
  --name hamster \
  -p 8080:8080 \
  hamster-wheel:1.0.1

curl -i http://127.0.0.1:8080/

# Dừng sạch với thời gian drain tối đa 30 giây
docker stop -t 30 hamster && docker rm hamster
```

> **Lưu ý quan trọng về địa chỉ listen:** Bên trong container, `hamster.toml` phải đặt `listen = "0.0.0.0:8080"` (và `0.0.0.0:8443` nếu dùng TLS). Nếu đặt `127.0.0.1:8080`, port mapping `-p` của Docker sẽ không thể truy cập từ bên ngoài container.

---

## 4. Triển khai Production với Volume & TLS/HTTP/2

### 4.1. Cấu hình `hamster.toml` cho container

Listener TLS phải dùng **cùng một số cổng** bên trong và bên ngoài container: chuyển hướng HTTPS (308) và header `Alt-Svc` của HTTP/3 ghi đúng cổng server đang lắng nghe, nên `-p 443:8443` sẽ đưa trình duyệt tới cổng `8443` không được mở. Docker Engine 20.10 trở lên cho phép user không phải root bind cổng 80/443.

Trong container, nên để `[server.log]` và `[server.access_log]` **không khai báo `path`** để log chảy trực tiếp ra `stdout`/`stderr` cho Docker logging driver / Kubernetes / Loki thu thập (nếu ghi ra file, mount volume thuộc quyền sở hữu `10001:10001`).

```toml
[server]
listen = "0.0.0.0:80"
max_connections = 2048

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true     # HTTP -> HTTPS (308); HTTP/2 bật mặc định
min_version = "1.2"

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/fullchain.pem"
key = "/etc/hamster-wheel/tls/privkey.pem"
names = ["example.com", "www.example.com"]
default = true

[server.admin]
listen = "127.0.0.1:9090"     # Dùng cho HEALTHCHECK cục bộ bên trong container

[server.log]
level = "info"
format = "json"

[server.access_log]           # Không đặt path -> JSONL ra stdout

[server.request_id]

[[hosts]]
name = "example.com"
aliases = ["www.example.com", "localhost", "127.0.0.1"]
deny_paths = ["/.git", "/vendor", "/storage"]
deny_names = [".env"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/public"
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000; includeSubDomains"
X-Content-Type-Options = "nosniff"
```

### 4.2. Docker Compose mẫu (Static + TLS + Proxy/WebSocket)

```yaml
services:
  hamster:
    image: hamster-wheel:1.0.1
    init: true
    restart: unless-stopped
    stop_grace_period: 30s
    read_only: true
    security_opt:
      - no-new-privileges:true
    ports:
      - "80:80"
      - "443:443"
      - "443:443/udp"      # chỉ cần khi bật server.tls.http3
    volumes:
      - ./hamster.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./public:/srv/public:ro
      - ./certs:/etc/hamster-wheel/tls:ro
    healthcheck:
      test: ["CMD", "bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/9090 && printf 'GET /ready HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n' >&3 && grep -q '200 OK' <&3"]
      interval: 10s
      timeout: 3s
      retries: 3
```

> Lưu ý phân quyền file bind-mount: file cấu hình và private key TLS trên host phải đọc được bởi `uid 10001` (`chown 0:10001 privkey.pem && chmod 0640 privkey.pem`). Tránh để `0644` (world-readable).

---

## 5. Chạy PHP / Laravel trong Docker

Có 2 mô hình triển khai PHP chuẩn với Hamster Wheel trong Docker:

### Mô hình A (Khuyên dùng cho Laravel / Symfony / PSR-15): 1 container gọn ghép Hamster vào `php:8.5-cli-bookworm`

Ưu điểm: không cần build PHP ZTS tùy biến, cập nhật bản vá PHP trực tiếp từ image chính thức `php:8.5-cli-bookworm`, dùng được `prefork = true` trên Linux.

```dockerfile
FROM hamster-wheel:1.0.1 AS hamster

FROM php:8.5-cli-bookworm

# Cài extension PHP ứng dụng cần (pcntl cho prefork = true; OPcache đã có sẵn trong PHP 8.5)
RUN docker-php-ext-install pcntl pdo_mysql

COPY --from=hamster /usr/bin/hamster-wheel /usr/bin/hamster-wheel
COPY --from=hamster /usr/share/hamster-wheel/php-worker /usr/share/hamster-wheel/php-worker
COPY --from=hamster /usr/share/doc/hamster-wheel /usr/share/doc/hamster-wheel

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

Cấu hình `hamster.toml` đi kèm:
```toml
[server]
listen = "0.0.0.0:8080"

[server.admin]
listen = "127.0.0.1:9090"

[[hosts]]
name = "app.example.com"
aliases = ["localhost", "127.0.0.1"]

[[hosts.locations]]
path = "/build"
handler = "static"
root = "/var/www/app/public"

[[hosts.locations]]
path = "/"
handler = "php_worker"
compress = ["zstd", "br", "gzip"]

[hosts.locations.php]
executable = "/usr/local/bin/php"
script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
workers = 4
prefork = true
max_requests = 10000
request_timeout = 30
startup_timeout = 30

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/app"
```

### Mô hình B (Ứng dụng PHP cổ điển): Docker Compose với sidecar `php:8.5-fpm-bookworm`

Hai container chia sẻ chung volume chứa mã nguồn `/var/www/site` và (tùy chọn) volume Unix socket `/run/php`:

```yaml
services:
  hamster:
    image: hamster-wheel:1.0.1
    init: true
    ports:
      - "8080:8080"
    volumes:
      - ./hamster-fpm.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./site:/var/www/site:ro
    depends_on:
      - php-fpm
    networks:
      - backend

  php-fpm:
    image: php:8.5-fpm-bookworm
    volumes:
      - ./site:/var/www/site:ro
    networks:
      backend:
        ipv4_address: 172.28.0.10

networks:
  backend:
    ipam:
      config:
        - subnet: 172.28.0.0/24
```

Trong `hamster-fpm.toml`:
```toml
[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "/var/www/site"

[hosts.locations.fastcgi]
servers = ["172.28.0.10:9000"]  # Chỉ nhận IP:port dạng số, không nhận tên service. Hoặc dùng chung volume Unix socket: ["unix:/run/php/fpm.sock"]
concurrency = 8
index = "index.php"
```

---

## 6. Reload & Vận hành trực tiếp trên Container đang chạy

```sh
# 1. Kiểm tra file cấu hình mới trước khi reload
docker exec hamster /usr/bin/hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate

# 2. Reload cấu hình (SIGUSR1) — không ngắt kết nối đang chạy
docker kill --signal=SIGUSR1 hamster

# 3. Reload riêng chứng chỉ TLS (SIGHUP) sau khi cập nhật cert mount
docker kill --signal=SIGHUP hamster

# 4. Xem log JSON (stdout + stderr)
docker logs -f --tail 100 hamster
```

---

## 7. Xử lý sự cố thường gặp trong Docker

| Triệu chứng | Nguyên nhân & cách xử lý |
| --- | --- |
| Không kết nối được qua `-p 8080:8080` | Kiểm tra `server.listen` trong `hamster.toml` đã là `0.0.0.0:8080` chưa (không dùng `127.0.0.1`). |
| `Permission denied` khi đọc cert hoặc ghi file log | Container chạy dưới `uid 10001`. Đổi group/quyền trên host cho `10001` (`chown -R 10001:10001 ./logs`) hoặc bỏ `path` trong `[server.log]`/`[server.access_log]` để ghi ra stdout/stderr. |
| `docker stop` mất đúng 10 giây rồi bị `SIGKILL` | Dùng `--init` + `docker stop -t 30` (hoặc `stop_grace_period: 30s` trong Compose) để khớp thời gian drain request. |
| `docker build` trên Windows báo lỗi `THIRD_PARTY_LICENSES.md` / `php-worker-files.txt` | Đảm bảo checkout từ nhánh có `.gitattributes` mới nhất (Dockerfile đã chuẩn hóa `tr -d '\r'` tự động). |
