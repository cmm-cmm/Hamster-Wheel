# Hướng dẫn chi tiết triển khai Hamster Wheel bằng Docker

Tài liệu hướng dẫn nạp/build image, chạy standalone, chạy với Docker Compose, cấu hình TLS/HTTP/2, reload không gián đoạn và ghép Hamster Wheel v1.2.1 (sản phẩm của [KonexForge](https://konexforge.com)) với PHP 8.5 / Laravel / PHP-FPM trong container.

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
docker pull cmmcmm/hamster-wheel:1.2.1
# Hoặc bản ổn định mới nhất:
docker pull cmmcmm/hamster-wheel:latest
```

(Mirror trên GitHub Container Registry: `ghcr.io/cmm-cmm/hamster-wheel:1.2.1`.)

### Cách B: Nạp từ gói đóng gói offline

```sh
sha256sum -c hamster-wheel-1.2.1-docker-linux-amd64.tar.gz.sha256
docker load -i hamster-wheel-1.2.1-docker-linux-amd64.tar.gz
docker images hamster-wheel
```

### Cách C: Tự build từ mã nguồn

**Linux / macOS:**
```sh
docker build -f packaging/docker/Dockerfile \
  -t hamster-wheel:1.2.1 \
  --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" \
  .
```

**Windows (PowerShell):**
```powershell
docker build -f packaging/docker/Dockerfile `
  -t hamster-wheel:1.2.1 `
  --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" `
  .
```

Kiểm tra nhãn OCI và cấu hình mặc định:
```sh
docker inspect --format '{{json .Config.Labels}}' hamster-wheel:1.2.1
docker run --rm hamster-wheel:1.2.1 --config /etc/hamster-wheel/hamster.toml --validate
```

---

## 3. Chạy nhanh & vận hành cơ bản

```sh
# Chạy kèm --init để PID 1 dọn tiến trình con sạch và chuyển tiếp tín hiệu đúng chuẩn
docker run -d --init \
  --name hamster \
  -p 8080:8080 \
  hamster-wheel:1.2.1

curl -i http://127.0.0.1:8080/

# Dừng sạch với thời gian drain tối đa 30 giây
docker stop -t 30 hamster && docker rm hamster
```

> **Lưu ý quan trọng về địa chỉ listen:** Bên trong container, `hamster.toml` phải đặt `listen = "0.0.0.0:8080"` (và `0.0.0.0:8443` nếu dùng TLS). Nếu đặt `127.0.0.1:8080`, port mapping `-p` của Docker sẽ không thể truy cập từ bên ngoài container.

> **Nhiều kết nối đồng thời:** mỗi kết nối là một file mở. Hamster tự nâng giới hạn lên mức cứng của container; nếu vẫn thấp hơn `max_connections`, log lúc khởi động có một dòng cảnh báo và các kết nối vượt mức phải chờ. Khi đó thêm `--ulimit nofile=65536:65536` vào `docker run` (Compose: `ulimits: { nofile: 65536 }`).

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
    image: hamster-wheel:1.2.1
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
FROM hamster-wheel:1.2.1 AS hamster

FROM php:8.5-cli-bookworm

# Cài extension PHP ứng dụng cần (pcntl cho prefork = true)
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
default = true                # nhận cả tên khác và địa chỉ IP; bỏ đi khi name đã là tên miền thật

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
workers = "auto"              # hai worker mỗi CPU, trong mức bộ nhớ cho phép; không ghi thì chỉ có 1
memory_limit = "256M"         # cho mỗi worker; không ghi thì theo PHP (128M)
prefork = true
max_requests = 10000
request_timeout = 30
startup_timeout = 30

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/app"
```

### Worker và bộ nhớ: đặt bao nhiêu, đặt ở đâu

Mỗi worker xử lý **một request tại một thời điểm**. `memory_limit` là lượng bộ nhớ một request được dùng trước khi PHP dừng nó.

**Nếu không đặt gì, container chạy 1 worker với 128 MB:**

| | Giá trị | Từ đâu ra |
| --- | --- | --- |
| `workers` | 1 | Mặc định của Hamster Wheel |
| `memory_limit` | 128M | Mặc định của PHP, vì image `php` chính thức không có `php.ini` |

Mức đó đủ để chạy thử. Khi có khách thật, các request phải xếp hàng sau một worker duy nhất, và quá 8 request chờ thì khách nhận `503`.

**Đặt bằng biến môi trường, không cần sửa `hamster.toml` hay build lại image:**

```sh
docker build -t my-app .
docker run -d --init --name my-app -p 8080:8080 \
  --cpus 2 --memory 2g \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  my-app
```

Docker Compose:

```yaml
services:
  app:
    build: .
    init: true
    restart: unless-stopped
    stop_grace_period: 30s
    ports:
      - "8080:8080"
    cpus: 2
    mem_limit: 2g
    environment:
      HAMSTER_PHP_WORKERS: auto
      HAMSTER_PHP_MEMORY_LIMIT: 256M
```

| Biến môi trường | Khóa trong `[hosts.locations.php]` | Nhận |
| --- | --- | --- |
| `HAMSTER_PHP_WORKERS` | `workers` | `1` tới `64`, hoặc `auto` |
| `HAMSTER_PHP_MEMORY_LIMIT` | `memory_limit` | `16M` tới `1024G`, hoặc `-1` nếu không giới hạn |
| `HAMSTER_PHP_OPCACHE` (từ 1.2.0) | `opcache` | `on`, `jit` hoặc `off`, xem [OPcache và JIT](#opcache-và-jit) |

- Thứ tự ưu tiên: **biến môi trường, rồi tới file, rồi tới mặc định.** Biến để trống coi như không đặt.
- `auto` = hai worker cho mỗi CPU, nhưng không quá ba phần tư bộ nhớ chia cho `memory_limit`. Nó theo `--cpus` và `--memory` của container. Nếu không đặt hai giới hạn này, nó tính cả máy, kể cả phần bộ nhớ mà cơ sở dữ liệu trên cùng máy đang cần.
- Viết `256M`, không viết `256MB`: máy chủ từ chối khởi động với giá trị sai và nói rõ lý do.
- Đổi hai giá trị này cần chạy lại container, reload không đổi được.

**Chọn theo cỡ máy:**

| Container | `HAMSTER_PHP_MEMORY_LIMIT` | `auto` cho |
| --- | --- | ---: |
| 1 CPU, 512 MB | `128M` | 2 worker |
| 1 CPU, 1 GB | `256M` | 2 worker |
| 2 CPU, 2 GB | `256M` | 4 worker |
| 2 CPU, 4 GB | `256M` | 4 worker, thử 8 nếu trang chủ yếu chờ cơ sở dữ liệu |
| 4 CPU, 4 GB | `256M` | 8 worker |
| 4 CPU, 8 GB | `512M` | 8 worker, thử 16 nếu trang chủ yếu chờ cơ sở dữ liệu |
| 8 CPU, 16 GB | `512M` | 16 worker |

Giữ **số worker × `memory_limit` thấp hơn bộ nhớ của container**. Khi hết bộ nhớ, kernel dừng worker ngay giữa request; máy chủ cảnh báo điều này lúc khởi động.

**Kiểm tra giá trị đang chạy:**

```sh
# Số worker, bộ nhớ mỗi worker và nơi mỗi giá trị được đặt
docker logs my-app 2>&1 | grep "worker pool"

# Bộ nhớ đang dùng so với giới hạn của container
docker stats --no-stream my-app

# Xem trước mà không khởi động gì
docker run --rm -e HAMSTER_PHP_WORKERS=auto my-app \
  --config /etc/hamster-wheel/hamster.toml --validate | grep -E "php_sizing|warning"
```

Dòng log có dạng:

```text
PHP worker pool localhost/: 4 workers (HAMSTER_PHP_WORKERS=auto, from 2 CPUs and a 2048 MiB memory limit); memory_limit per worker 256M (from HAMSTER_PHP_MEMORY_LIMIT)
```

Đọc thêm: [`PHP_SIZING.md`](PHP_SIZING.md) (tiếng Anh).

### OPcache và JIT

OPcache giữ lại code PHP đã biên dịch và tối ưu; JIT dịch tiếp những phần chạy nhiều nhất thành mã máy. PHP tắt cả hai với chương trình dòng lệnh, mà worker là chương trình dòng lệnh, nên image `php` chính thức chạy worker **không có OPcache** nếu bạn không đặt gì.

**Cả hai là tùy chọn được đề xuất, không bắt buộc:** Hamster Wheel và ứng dụng của bạn vẫn chạy khi không có chúng.

**Bật bằng một biến môi trường** (cần bản 1.2.0 trở lên), không phải sửa Dockerfile hay build lại image:

```sh
docker run -d --init --name my-app -p 8080:8080 \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  -e HAMSTER_PHP_OPCACHE=jit \
  my-app
```

| Giá trị | OPcache | JIT |
| --- | --- | --- |
| `on` | bật | tắt |
| `jit` | bật | bật, kiểu tracing |
| `off` | tắt, và không nhắc nữa | tắt |
| không đặt | theo thiết lập của PHP, như trước | theo thiết lập của PHP |

Trong `hamster.toml` là `opcache = "jit"` ở `[hosts.locations.php]`. Biến thắng file, và cả hai thắng `php.ini`. Bản 1.1.1 trở về trước bỏ qua biến này và từ chối khóa `opcache`.

**Muốn đặt trong image, hoặc đang dùng bản 1.1.1 trở về trước:** thêm vào Dockerfile, phía trên dòng `USER`, rồi build lại.

```dockerfile
RUN printf 'opcache.enable_cli=1\nopcache.jit=tracing\n' \
  > "$PHP_INI_DIR/conf.d/hamster.ini"
```

**Kiểm tra** (từ bản 1.2.0):

```sh
docker logs my-app 2>&1 | grep OPcache
# PHP worker pool localhost/: PHP 8.5.14, OPcache on, JIT on (tracing); from HAMSTER_PHP_OPCACHE=jit
```

Khi OPcache tắt mà bạn chưa chọn gì, log có một dòng đề xuất bật nó; máy chủ vẫn chạy bình thường. `--validate` in cùng nội dung ở dòng `php_opcache=` và `warning=`.

- **Tốc độ:** đo với một ứng dụng Laravel 12 nhỏ, PHP 8.5.14, 4 worker, OPcache nhanh hơn 3 tới 18%, thêm JIT thì 14 tới 31%. Chưa đo với ứng dụng có cơ sở dữ liệu.
- **Bộ nhớ:** mỗi worker có bộ đệm riêng, nằm ngoài `memory_limit`. Với 4 worker, tổng tăng từ 146 lên 228 MiB khi bật cả hai. `prefork = true` dùng chung một bộ đệm nên chỉ còn 100 MiB.
- **JIT cần bản PHP đã vá CVE-2026-150691:** 8.5.14, 8.4.29, 8.3.38, 8.2.37 hoặc 8.6.1 trở lên. Chạy `docker pull php:8.5-cli-bookworm` trước khi build để có bản mới nhất. Với `prefork = true` trên PHP cũ hơn, `HAMSTER_PHP_OPCACHE=jit` chỉ bật OPcache, không bật JIT, và log ghi rõ lý do.
- **Sửa code khi đang phát triển:** khi OPcache bật, worker giữ cả những file được đọc lại ở mỗi request, như template. Gửi `SIGUSR2` sau khi sửa, hoặc đặt `opcache.revalidate_freq=0` trong `php.ini` ở máy phát triển.

### Nạp code PHP mới

Worker giữ nguyên code đã nạp lúc khởi động. Reload cấu hình (`SIGUSR1`) **không** nạp code PHP mới.

- **Code nằm trong image** (Dockerfile ở trên): build lại image rồi chạy container mới.
- **Code được mount từ host:** thay các worker, không request nào bị rớt:

  ```sh
  docker kill --signal=SIGUSR2 my-app
  docker logs --tail 5 my-app
  ```

> **Bản 1.0.1 trở về trước** chưa nhận `SIGUSR2` và sẽ dừng hẳn khi nhận tín hiệu này: hãy khởi động lại container. Hai biến môi trường ở trên cũng chưa có ở các bản đó.

Một worker chạy thử code mới trước. Nếu nó không khởi động được, các worker cũ vẫn phục vụ và log ghi lý do. Trong chốc lát code cũ và mới chạy song song, nên migration cơ sở dữ liệu phải hợp với cả hai.

### Mô hình B (Ứng dụng PHP cổ điển): Docker Compose với sidecar `php:8.5-fpm-bookworm`

Hai container chia sẻ chung volume chứa mã nguồn `/var/www/site` và (tùy chọn) volume Unix socket `/run/php`:

```yaml
services:
  hamster:
    image: hamster-wheel:1.2.1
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

# 3. Nạp code PHP mới được mount từ host (SIGUSR2) — thay lần lượt từng worker
docker kill --signal=SIGUSR2 hamster

# 4. Reload riêng chứng chỉ TLS (SIGHUP) sau khi cập nhật cert mount
docker kill --signal=SIGHUP hamster

# 5. Xem log JSON (stdout + stderr)
docker logs -f --tail 100 hamster
```

> Nếu reload không nhận thay đổi trong `hamster.toml`: một số trình soạn thảo lưu bằng cách thay hẳn file, còn container giữ bản cũ của file được mount riêng lẻ. Hãy khởi động lại container, hoặc mount cả thư mục chứa `hamster.toml`.

---

## 7. Xử lý sự cố thường gặp trong Docker

| Triệu chứng | Nguyên nhân & cách xử lý |
| --- | --- |
| Không kết nối được qua `-p 8080:8080` | Kiểm tra `server.listen` trong `hamster.toml` đã là `0.0.0.0:8080` chưa (không dùng `127.0.0.1`). |
| Trang PHP chậm khi có vài người cùng mở, hoặc `503 PHP Worker Queue Full` | Container chạy 1 worker vì chưa đặt gì. Xem `docker logs … \| grep "worker pool"`, rồi đặt `HAMSTER_PHP_WORKERS` (mục 5). |
| `Allowed memory size of … bytes exhausted`, trang trả `502` hoặc `500` | Một request chạm `memory_limit`. Tăng `HAMSTER_PHP_MEMORY_LIMIT` (mục 5). |
| Log có `runs without OPcache, which is recommended but optional` | Đây là đề xuất, không phải lỗi. Đặt `HAMSTER_PHP_OPCACHE=jit` hoặc `on` để PHP chạy nhanh hơn (mục 5), hoặc `off` để không nhắc nữa. |
| Log có `out of memory`, worker bị `SIGKILL` | Container hết bộ nhớ. Giảm số worker hoặc `memory_limit`, hoặc tăng `--memory`. |
| `404 Not Found`, nội dung `Unknown Host` | Mở bằng tên hoặc IP không có trong `name`/`aliases`. Thêm vào `aliases`, hoặc đặt `default = true` cho host đó. |
| Sửa code PHP mà trang không đổi | Worker giữ code cũ. Gửi `SIGUSR2`, hoặc build lại image (mục 5). |
| `php.prefork needs Linux and the pcntl extension` | Thêm `docker-php-ext-install pcntl` vào Dockerfile, hoặc bỏ `prefork = true`. |
| Image `hamster-wheel` báo không tìm thấy `php` | Image này không có PHP. Dùng Dockerfile ở Mô hình A, hoặc PHP-FPM ở Mô hình B. |
| `Permission denied` khi đọc cert hoặc ghi file log | Container chạy dưới `uid 10001`. Đổi group/quyền trên host cho `10001` (`chown -R 10001:10001 ./logs`) hoặc bỏ `path` trong `[server.log]`/`[server.access_log]` để ghi ra stdout/stderr. |
| `docker stop` mất đúng 10 giây rồi bị `SIGKILL` | Dùng `--init` + `docker stop -t 30` (hoặc `stop_grace_period: 30s` trong Compose) để khớp thời gian drain request. |
| `docker build` trên Windows báo lỗi `THIRD_PARTY_LICENSES.md` / `php-worker-files.txt` | Đảm bảo checkout từ nhánh có `.gitattributes` mới nhất (Dockerfile đã chuẩn hóa `tr -d '\r'` tự động). |
