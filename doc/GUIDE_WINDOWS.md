# Hướng dẫn chi tiết triển khai Hamster Wheel trên Windows

Tài liệu hướng dẫn từng bước từ lúc giải nén gói **Hamster Wheel v1.2.1** (`hamster-wheel-1.2.1-windows-x86_64.zip`, sản phẩm của [KonexForge](https://konexforge.com)) cho tới khi chạy ổn định ở môi trường production trên Windows (bao gồm Static, HTTPS/HTTP/2, Reverse Proxy/WebSocket, PHP Worker/Laravel, FastCGI `php-cgi.exe`, Windows Service bằng WinSW, giám sát, nâng cấp và xử lý sự cố).

---

## 1. Yêu cầu hệ thống & cấu trúc gói

- **Hệ điều hành:** Windows 10/11 hoặc Windows Server 2019 / 2022 / 2025 (x64).
- **Runtime C++:** **Không bắt buộc.** Binary phát hành trong ZIP được biên dịch với `+crt-static`, tự chạy độc lập mà không cần cài Microsoft Visual C++ Redistributable.
- **PHP (chỉ cần khi chạy PHP):** Bản **PHP 8.5.14+ NTS x64 (VS17)** từ `windows.php.net` (bản cũ hơn thiếu các bản vá bảo mật ngày 17/12/2026; tuyệt đối không dùng bản Thread Safe / TS cho `php_worker`).

Cấu trúc bên trong `hamster-wheel-1.2.1-windows-x86_64.zip`:

```text
hamster-wheel-1.2.1-windows-x86_64/
  hamster-wheel.exe          Binary chính (đã nhúng icon & thông tin KonexForge)
  hamster.toml               Cấu hình mẫu khởi đầu (Static :8080 + Admin :9090)
  public/index.html          Trang tĩnh mẫu
  php-worker/                Thư viện giao thức & adapter PHP (worker, laravel, symfony, psr15)
  winsw/                     Mẫu cấu hình & companion extension chạy Windows Service (WinSW 2.11.0)
  doc/                       Tài liệu kỹ thuật & hamster.reference.toml
  LICENSE                    Giấy phép MIT
  THIRD_PARTY_LICENSES.md    Giấy phép toàn bộ crate Rust được liên kết
```

---

## 2. Xác minh & chạy thử lần đầu

### Bước 1: Kiểm tra SHA-256

```powershell
$actual = (Get-FileHash .\hamster-wheel-1.2.1-windows-x86_64.zip -Algorithm SHA256).Hash.ToLower()
$expected = (Get-Content .\hamster-wheel-1.2.1-windows-x86_64.zip.sha256).Split()[0].ToLower()
if ($actual -ne $expected) { throw "SHA-256 mismatch!" } else { "SHA-256 OK: $actual" }
```

### Bước 2: Giải nén vào thư mục triển khai

```powershell
Expand-Archive .\hamster-wheel-1.2.1-windows-x86_64.zip -DestinationPath C:\
Rename-Item C:\hamster-wheel-1.2.1-windows-x86_64 C:\hamster
cd C:\hamster
```

> Mọi đường dẫn tương đối trong `hamster.toml` (như `root = "public"`, `path = "logs/access.jsonl"`) được tính tương đối theo **thư mục chứa file `hamster.toml`**, không phụ thuộc thư mục làm việc hiện tại.

### Bước 3: Kiểm tra cấu hình và khởi chạy

```powershell
.\hamster-wheel.exe --config C:\hamster\hamster.toml --validate
.\hamster-wheel.exe --config C:\hamster\hamster.toml
```

- `--validate` biên dịch toàn bộ cấu hình (TLS, đường dẫn gốc, PHP path, upstream, headers) mà **không mở port, không spawn worker, không tạo file log** (chỉ chạy `php.exe` trong chốc lát để hỏi thiết lập của nó), nên luôn an toàn để chạy song song khi server đang phục vụ.
- Mở PowerShell thứ hai để kiểm tra:

```powershell
curl.exe -i http://127.0.0.1:8080/
curl.exe http://127.0.0.1:9090/health
curl.exe http://127.0.0.1:9090/ready
curl.exe http://127.0.0.1:9090/metrics
```

- Nhấn `Ctrl+C` để drain kết nối đang chạy và dừng sạch.
- Nhấn `Ctrl+Break` (khi chạy trong console) để reload chứng chỉ TLS mà không ngắt kết nối.

---

## 3. Cấu hình theo từng kịch bản sử dụng

### 3.1. Website tĩnh + HTTPS + HTTP/2 + Nén tự động

HTTP/2 được **bật mặc định** khi có `[server.tls]` (muốn tắt đặt `http2 = false`).

```toml
[server]
listen = "0.0.0.0:80"
max_connections = 2048

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true     # Tự chuyển hướng toàn bộ HTTP -> HTTPS (308)
min_version = "1.2"           # "1.2" hoặc "1.3"

[[server.tls.certificates]]
cert = "C:/hamster/certs/fullchain.pem"
key = "C:/hamster/certs/privkey.pem"
names = ["example.com", "www.example.com"]
default = true

[server.control]
name = "prod-edge"

[server.admin]
listen = "127.0.0.1:9090"

[server.log]
level = "info"
format = "json"
path = "logs/server.log"
rotate_bytes = 10485760       # 10 MiB
keep = 4

[server.access_log]
path = "logs/access.jsonl"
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
root = "C:/www/site/public"
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000; includeSubDomains"
X-Content-Type-Options = "nosniff"
```

> Trên Windows, kiểm tra đường dẫn chống path traversal / symlink / junction escape được thực thi trực tiếp trên **file handle đã mở** qua `GetFinalPathNameByHandleW`.

### 3.2. Persistent PHP Worker (Laravel Octane, Symfony, PSR-15, PHP thuần)

1. Cài **PHP 8.5.14+ NTS x64** vào `C:\php\8.5\`, kiểm tra `C:\php\8.5\php.exe -v`.
2. Cấu hình pool worker trong `hamster.toml` (dùng dấu `/` hoặc `\\` trong chuỗi TOML):

```toml
[[hosts.locations]]
path = "/build"
handler = "static"
root = "C:/apps/my-laravel/public"
precompressed = ["br", "gzip"]

[[hosts.locations]]
path = "/"
handler = "php_worker"
compress = ["zstd", "br", "gzip"]

[hosts.locations.php]
executable = "C:/php/8.5/php.exe"
script = "C:/hamster/php-worker/laravel_worker.php"
workers = "auto"              # Hai worker mỗi CPU, trong mức bộ nhớ cho phép. Không ghi thì chỉ có 1 worker
memory_limit = "256M"         # Cho mỗi worker. Không ghi thì theo php.ini
startup_timeout = 30          # Nên đặt >= 30s trên Windows có Defender quét file lần đầu
request_timeout = 30
max_requests = 10000          # Tự động thay mới worker định kỳ tránh rò rỉ bộ nhớ app
max_request_body = 2097152    # 2 MiB (tối đa 6 MiB)

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "C:/apps/my-laravel"
APP_ENV = "production"
```

3. **Bật OPcache (đề xuất, không bắt buộc).** PHP tắt OPcache với chương trình dòng lệnh, mà worker là chương trình dòng lệnh. Từ bản 1.2.0, thêm vào `[hosts.locations.php]` rồi khởi động lại máy chủ:

```toml
opcache = "on"                # hoặc "jit": thêm JIT, "off": tắt hẳn và không nhắc
```

   - **Bản 1.1.1 trở về trước:** thêm `opcache.enable_cli=1` vào `C:\php\8.5\php.ini` (chưa có thì chép từ `php.ini-production`).
   - **Kiểm tra:** từ bản 1.2.0, máy chủ ghi trạng thái OPcache và JIT vào log lúc khởi động và trong `--validate` (`php_opcache=`), và đề xuất bật khi OPcache tắt mà bạn chưa chọn gì; máy chủ vẫn chạy bình thường.
   - **JIT:** `opcache = "jit"` bật thêm JIT; mức tăng tốc trên Windows chưa được đo. Nên dùng thiết lập này thay cho `php.ini`: nó cho mỗi worker một bộ đệm riêng. Nếu bật OPcache trong `php.ini`, mọi tiến trình PHP của cùng một tài khoản dùng chung một bộ đệm, đôi khi làm worker dừng lúc khởi động (`0xc0000005`), và JIT khi đó chỉ an toàn từ PHP 8.5.14, 8.4.29, 8.3.38, 8.2.37 hoặc 8.6.1 (CVE-2026-150691).
   - **Bộ nhớ:** Windows dành sẵn cho mỗi worker 128 MB, thêm 64 MB nếu có JIT. Phần này hiện ở cột *Commit size*, bộ nhớ dùng thật ít hơn nhiều.
   - **Khi bật OPcache trong `php.ini`, giữ `opcache.validate_timestamps=1`** (mặc định). Nếu đặt `0`, `--control reload-workers` vẫn chạy code cũ, vì worker mới dùng chung bộ đệm với worker cũ; khi đó phải khởi động lại máy chủ.
   - Chi tiết: [`PHP_SIZING.md`](PHP_SIZING.md), mục *OPcache and JIT*.

- **Các adapter có sẵn trong `C:\hamster\php-worker\`:**
  - `worker.php`: mẫu PHP worker thuần.
  - `laravel_worker.php`: Laravel + Octane (đặt `HAMSTER_LARAVEL_PATH`).
  - `symfony_worker.php`: Symfony HttpKernel (xem [`PHP_APPLICATION_COMPATIBILITY.md`](PHP_APPLICATION_COMPATIBILITY.md)).
  - `psr15_worker.php`: PSR-15 / Slim (xem [`PHP_APPLICATION_COMPATIBILITY.md`](PHP_APPLICATION_COMPATIBILITY.md)).
- **Lưu ý quy tắc đồng bộ:** Luôn cập nhật `php-worker/` cùng bản với `hamster-wheel.exe`. Không sửa bỏ chế độ blocking pipe trên Windows trong `worker.php` (nếu mất sẽ xuất hiện độ trễ bậc 15.625 ms theo timer quantum của Windows).
- **Khuyến nghị Windows Defender:** Nếu ứng dụng Laravel có hàng chục nghìn file trong `vendor/`, cân nhắc loại trừ thư mục `vendor/` và `storage/framework/views/` khỏi quét on-access hoặc đặt `startup_timeout = 60` để tránh cold-start chậm khi khởi động lần đầu.

### 3.3. Ứng dụng PHP cổ điển qua FastCGI (`php-cgi.exe`)

Dành cho WordPress, DokuWiki hoặc code PHP gọi `header()`, `setcookie()`, `$_SESSION` theo mô hình SAPI truyền thống.

Trên Windows, mỗi tiến trình `php-cgi.exe` chỉ xử lý **1 request tại một thời điểm** (`concurrency = 1`). Khởi chạy trước N tiến trình `php-cgi.exe` trên các cổng loopback riêng:

```powershell
$env:PHP_FCGI_MAX_REQUESTS = '0'
Start-Process -NoNewWindow -FilePath 'C:\php\8.5\php-cgi.exe' -ArgumentList '-b','127.0.0.1:9001','-d','display_errors=0'
Start-Process -NoNewWindow -FilePath 'C:\php\8.5\php-cgi.exe' -ArgumentList '-b','127.0.0.1:9002','-d','display_errors=0'
```

Cấu hình trong `hamster.toml`:

```toml
[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "C:/www/legacy-php"

[hosts.locations.fastcgi]
servers = ["127.0.0.1:9001", "127.0.0.1:9002"]
concurrency = 1
index = "index.php"
keep_connections = true
resolve_cache = 1
```

> Hamster không quản lý vòng đời `php-cgi.exe` bên ngoài; quản trị viên cần giám sát/khởi động lại `php-cgi.exe` bằng service riêng. Hamster cũng không đọc `.htaccess` — hãy chặn các thư mục nhạy cảm bằng `deny_paths` / `deny_names` hoặc location `handler = "not_found"`.

### 3.4. Reverse Proxy, Failover, Health Check & WebSocket

```toml
[[hosts.locations]]
path = "/api"
handler = "proxy"

[hosts.locations.proxy]
upstreams = ["http://127.0.0.1:3001", "http://127.0.0.1:3002"]
fail_timeout = 10
preserve_host = true
websocket = true
websocket_idle_timeout = 300
websocket_max_connections = 256   # Chặn WebSocket chiếm hết server.max_connections

[hosts.locations.proxy.health_check]
path = "/health"
interval = 5
timeout = 2
fails = 2
passes = 2
```

---

## 4. Vận hành không cần console & cài Windows Service (WinSW)

### 4.1. Điều khiển qua Named Pipe (`[server.control]`)

Named pipe được bảo vệ bằng Windows DACL `D:P(A;;GA;;;SY)(A;;GA;;;OW)` (chỉ LocalSystem và tài khoản sở hữu tiến trình được phép truy cập, từ chối kết nối từ xa).

```powershell
# Kiểm tra trạng thái: pid, generation, uptime, workers, certs, rotation
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control status

# Kiểm tra sống nhanh
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control ping

# Reload cấu hình transactional (lỗi sẽ giữ nguyên generation cũ)
.\hamster-wheel.exe --config C:\hamster\hamster.toml --validate
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control reload

# Nạp code PHP mới: thay lần lượt từng PHP worker, không rớt request
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control reload-workers

# Reload chứng chỉ TLS sau khi thay file PEM
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control reload-certificates

# Dừng sạch (drain kết nối & gửi SHUTDOWN tới toàn bộ PHP worker)
.\hamster-wheel.exe --config C:\hamster\hamster.toml --control stop
```

### 4.2. Cài đặt Windows Service bằng WinSW 2.11.0

1. Tạo thư mục `C:\hamster\logs\` và cấp quyền ghi cho tài khoản chạy service (mặc định `NT AUTHORITY\LocalService`, hoặc tài khoản chuyên biệt có quyền đọc `C:\hamster\` + thư mục web + private key TLS).
2. Sao chép các file trong `C:\hamster\winsw\` (`HamsterWheelService.xml` và companion extension) cùng `WinSW.NET461.exe` (phiên bản 2.11.0 đã xác minh hash) vào `C:\hamster\`.
3. Chỉnh sửa đường dẫn `--config` và tên control endpoint trong `HamsterWheelService.xml`.
4. Chạy PowerShell với quyền Administrator:

```powershell
cd C:\hamster
.\HamsterWheelService.exe install
.\HamsterWheelService.exe start
Get-Service HamsterWheel
```

Xem chi tiết kiểm thử vòng đời service, kiểm soát crash wrapper và quyền tài khoản tại [`WINDOWS_OPERATIONS.md`](WINDOWS_OPERATIONS.md).

---

## 5. Bảo mật tệp tin & Firewall trên Windows

- **Private key TLS & `hamster.toml` (có `[php.env]`):** dùng `icacls` gỡ quyền đọc của `Users` / `Everyone`, chỉ giữ `SYSTEM`, `Administrators` và tài khoản chạy service:
  ```powershell
  icacls C:\hamster\hamster.toml /inheritance:r /grant:r "SYSTEM:(F)" "Administrators:(F)" "NT AUTHORITY\LocalService:(R)"
  icacls C:\hamster\certs\privkey.pem /inheritance:r /grant:r "SYSTEM:(F)" "Administrators:(F)" "NT AUTHORITY\LocalService:(R)"
  ```
- **Cổng Admin (`127.0.0.1:9090`):** giữ trên loopback; không mở trên Windows Firewall ra mạng công cộng vì `/metrics` không có xác thực.
- **Mở cổng công khai:** chỉ mở TCP `80` và `443` trên Windows Firewall nếu phục vụ trực tiếp.

---

## 6. Nâng cấp & Rollback không mất dữ liệu

1. Giải nén phiên bản mới ra thư mục tạm `C:\hamster-new\`.
2. Đổi tên binary đang chạy (Windows cho phép rename file `.exe` đang mở):
   ```powershell
   Rename-Item C:\hamster\hamster-wheel.exe hamster-wheel.exe.prev
   Copy-Item C:\hamster-new\hamster-wheel.exe C:\hamster\hamster-wheel.exe
   ```
3. Kiểm tra cấu hình hiện tại bằng binary mới trước khi dừng bản cũ:
   ```powershell
   C:\hamster\hamster-wheel.exe --config C:\hamster\hamster.toml --validate
   ```
4. Nếu `--validate` trả về `configuration=ok` (exit 0):
   - Dừng bản cũ (`.\HamsterWheelService.exe stop` hoặc `--control stop`), đợi tiến trình thoát hẳn.
   - Cập nhật đồng bộ `C:\hamster\php-worker\*` từ `C:\hamster-new\php-worker\*`.
   - Khởi động bản mới (`.\HamsterWheelService.exe start`) và kiểm tra `/ready` + `--control status`.
5. **Rollback nhanh nếu gặp sự cố:** dừng service, đổi lại `hamster-wheel.exe.prev` -> `hamster-wheel.exe`, khôi phục `php-worker/` cũ và start lại.

---

## 7. Xử lý sự cố thường gặp trên Windows

| Triệu chứng | Nguyên nhân & cách xử lý |
| --- | --- |
| `--validate` báo lỗi `missing ...` hoặc sai cú pháp | Đọc dòng/cột báo lỗi (Hamster không in lại nội dung dòng để tránh lộ mật khẩu `env`). Chú ý trong TOML nên dùng `/` thay cho `\` ở đường dẫn Windows. |
| `php_worker` không đạt READY khi khởi động | Kiểm tra `C:\php\8.5\php.exe -v` (đảm bảo bản NTS x64), kiểm tra xem PHP có in deprecation warning ra `stdout` không (`display_errors=0`, chuyển log PHP ra `stderr`), và tăng `startup_timeout = 30..60` nếu app lớn. |
| `--control ...` báo `Access is denied` | Phải chạy lệnh `--control` bằng đúng tài khoản sở hữu tiến trình server (hoặc `SYSTEM` khi chạy dưới LocalSystem). |
| Lỗi `bind` cổng 80/443 | Kiểm tra cổng đang bị IIS / HTTP.sys / tiến trình khác chiếm (`netstat -ano | findstr :80`). |
| Thay đổi `server.listen`, `server.tls.listen`, `php.*` khi `--control reload` bị từ chối | Các nhóm khóa đánh dấu `restart` trong [`hamster.reference.toml`](hamster.reference.toml) yêu cầu khởi động lại có kiểm soát; bản cũ vẫn tiếp tục phục vụ bình thường khi reload bị từ chối. |
