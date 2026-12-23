# Hướng cải tiến tiếp theo sau 1.1.0 (23/12/2026)

Yêu cầu: tìm giải pháp và công nghệ để Hamster Wheel nhanh hơn, ổn định hơn nữa,
đo thử những hướng đáng giá nhất, rồi xếp hạng. Nhãn FACT là số đo trên Hamster
hoặc điều đọc thấy trong nguồn; CLAIM là số của người khác, chưa đo lại;
INFERENCE là suy luận. Số đầy đủ: `doc/BENCHMARKS.md`, mục "Next steps after
1.1.0"; dữ liệu thô: `benchmarks/results/next_steps_20261223.jsonl`.

## 1. Kết luận

Phần của server chỉ còn khoảng 10% CPU của một request Laravel (115 trong
1.190 µs ở `/login`). Muốn nhanh hơn nữa phải làm ba việc: để PHP chạy nhanh hơn,
để PHP không phải đợi, hoặc không gọi PHP.

| Thứ tự | Hướng | Lợi đo được | Rủi ro | Công sức |
|---|---|---|---|---|
| 1 | Bật OPcache và tracing JIT bằng một thiết lập, tùy chọn | Laravel +14% đến +31% RPS | Thấp; JIT cần PHP 8.5.14 trở lên | Nhỏ, đã vào `dev` (PR #114) |
| 2 | Tự tăng giảm số worker, giới hạn thời gian đợi, số liệu hàng đợi | Trang đợi DB 20 ms: 8,2 lần với 32 worker, 15,4 lần với 64 | Vừa; đụng vào DB nếu không có trần | Vừa |
| 3 | Bộ nhớ đệm trang công khai theo `Cache-Control`, tùy chọn | 22 lần trên trang đệm được | Vừa; đệm nhầm trang riêng tư là lỗi nặng | Vừa |
| 4 | Build PGO cho PHP trong image Docker và cho chính Hamster | PHP: thêm 6–8% Laravel, cộng dồn với JIT; Hamster: không giữ (mục 2.5) | Vừa; phải build lại mỗi bản vá PHP | Vừa, tốn công lâu dài |
| 5 | Log request chậm và kiểm thử giao thức trong CI | Không tăng tốc; tìm lỗi trước người dùng | Thấp | Nhỏ đến vừa |

Đã xong trong đợt này, vào `dev`: khởi động lại dưới systemd không từ chối kết nối
(PR #115), hyper 1.12.0 và Tokio 1.54.2 (PR #116).

So với FrankenPHP 1.14.1 trên Laravel, bốn worker, JIT bật ở cả hai bên:
1,22–1,30 lần; thêm PHP build PGO cho Hamster: 1,32–1,47 lần. INFERENCE: hướng 1
và 4 cộng lại đưa Laravel tới sát mốc 1,5 lần nhưng chưa qua; hướng 2 và 3 không
thay đổi các ô đó mà giúp những trang thật, vốn đợi DB hoặc giống nhau cho mọi
khách.

**Quyết định ngày 23/12/2026.** Không làm hướng 2: chịu tải database là việc của
người thiết kế database, không phải của Hamster. Số worker vẫn cố định như người
dùng đặt; không có `workers_max` và giới hạn hàng đợi mới. Làm tiếp: build PGO cho
chính Hamster (một phần của hướng 4; đã đo lại và **không giữ**, xem mục 2.5), rồi
hướng 5 (log request chậm và kiểm thử giao thức trong CI: đã làm). PHP build PGO và bộ nhớ đệm
trang công khai chưa quyết. Mục 2.2 giữ lại làm số đo tham khảo, ví dụ khi chọn
số worker với `prefork`.

## 2. Hiệu suất

### 2.1 OPcache và JIT (hướng 1)

- **Cách chạy.** Worker của Hamster là PHP CLI, và PHP tắt OPcache cho CLI theo
  mặc định (`opcache.enable_cli=0`, `opcache.jit=disable`). Tracing JIT dịch các
  đoạn code chạy nhiều thành mã máy; worker sống lâu nên trả đủ chi phí dịch.
- **FACT**, PHP 8.5.14, bốn worker, C16, so với OPcache tắt:

  | | `/login` RPS | welcome RPS | RAM bốn worker | RAM với `prefork` |
  |---|---:|---:|---:|---:|
  | Tắt | 3.123 | 2.251 | 146 MiB | 81 MiB |
  | OPcache | +3% | +18% | 176 MiB | 85 MiB |
  | Tracing JIT | +14% | +31% | 228 MiB | 100 MiB |
  | Function JIT | -11% | +5% | 260 MiB | 108 MiB |

- FACT: function JIT còn làm khởi động lâu thêm khoảng 3 giây. Không dùng.
- CLAIM: tài liệu của FrankenPHP cũng khuyên `opcache.jit = tracing`, với CPU
  Laravel ở chế độ worker giảm 7–13%
  ([nguồn](https://frankenphp.dev/docs/performance/)).
- **Rủi ro.** CVE-2026-150691 là lỗi của JIT, sửa ở PHP 8.5.14, 8.4.29, 8.3.38
  và 8.2.37 ([Debian](https://security-tracker.debian.org/CVE-2026-150691)).
  JIT chỉ nên bật từ các bản đó.
- Linux, Docker và Windows đều dùng được; `prefork` chỉ có trên Linux. Khóa mới,
  không đặt thì không đổi gì, nên hợp với cam kết 1.x. Đã vào `dev`
  (`HAMSTER_PHP_OPCACHE`, PR #114).

### 2.2 Tự tăng giảm worker (hướng 2, không làm)

- **Vấn đề.** Một worker PHP phục vụ một request mỗi lúc. Trang đợi DB 20 ms giữ
  worker mà không dùng CPU. Bốn worker như vậy chỉ được khoảng 200 request mỗi
  giây dù máy còn rảnh. `workers = "auto"` hiện chỉ là hai worker mỗi CPU.
- **FACT**, trang Laravel đợi 20 ms, 64 kết nối:

  | Worker | RPS | RAM | Khởi động |
  |---|---:|---:|---:|
  | 4 | 183 | 221 MiB | |
  | 8 | 362 | 416 MiB | |
  | 32 | 1.120 | 1.580 MiB | 2,5 s |
  | 32, `prefork` | 1.497 | 198 MiB | |
  | 64, `prefork` | 2.817 | 317 MiB | 0,4 s |

- FACT: worker tạo bằng `prefork` sẵn sàng sau 4–8 ms, nên có thể tạo ngay khi
  request bắt đầu phải đợi.
- **Cách người khác làm.** FrankenPHP thêm thread khi request đợi quá 5 ms và CPU
  dưới 80%, bớt thread rảnh quá 5 giây
  ([mã nguồn](https://github.com/php/frankenphp/blob/main/scaling.go)). php-fpm
  có `pm = dynamic` với trần `max_children`
  ([nguồn](https://www.php.net/install.fpm.configuration)).
- **Đề xuất.** Khóa mới `workers_max` (không đặt thì giữ số worker cố định như
  nay), một giới hạn thời gian đợi trong hàng đợi trả 503 kèm `Retry-After`, và số
  liệu `/metrics` về worker bận, độ dài hàng đợi, thời gian đợi. Khi quá tải,
  Facebook giữ hàng đợi ngắn bằng cách này để request mới vẫn kịp trả lời
  ([Fail at Scale](https://blog.acolyer.org/2015/11/19/fail-at-scale-controlling-queue-delay/)).
- **Rủi ro.** Nhiều worker là nhiều kết nối DB, nên phải có trần. App không sẵn
  sàng cho `prefork` (mở kết nối lúc boot) vẫn tăng được nhưng tốn RAM.
- Trên Windows không có `fork`: vẫn tăng giảm được, mỗi worker tốn đủ RAM và thời
  gian boot. INFERENCE: lợi ít hơn trên Linux, chưa đo.

### 2.3 Bộ nhớ đệm trang công khai (hướng 3)

- **Cách chạy.** App ghi `Cache-Control: public, max-age=60` hoặc `s-maxage`.
  Hamster giữ response đó trong RAM và trả lại mà không gọi PHP, theo
  [RFC 9111](https://www.rfc-editor.org/rfc/rfc9111.html). Nhiều request cùng lúc
  cho một trang chưa có chỉ gọi PHP một lần.
- **FACT**, bản thử trên trang Laravel: 3.657 lên 81.938 RPS (22,4 lần), CPU mỗi
  request 968 xuống 24 µs, p99 7,8 xuống 0,39 ms.
- **Rủi ro.** Laravel đặt cookie phiên trên mọi trang của nhóm `web`; những
  response có `Set-Cookie`, `private`, `no-store`, hoặc request có
  `Authorization` không bao giờ được đệm. Vì vậy app phải đưa trang công khai ra
  khỏi nhóm `web` hoặc bỏ cookie ở đó
  ([hướng dẫn cho Laravel](https://tideways.com/profiler/blog/using-cache-control-headers-in-laravel-for-http-caching-with-cloudflare)).
  Tắt mặc định, có trần RAM, có cách xóa.
- Như nhau trên Linux, Docker và Windows. Trang sau đăng nhập không được lợi.

### 2.4 PHP build bằng PGO (hướng 4)

- **Cách chạy.** Build PHP hai lần: lần đầu ghi lại đường code Laravel hay chạy,
  lần sau trình biên dịch tối ưu theo đó.
- **FACT**, PHP 8.5.13 cùng trình biên dịch và cờ, `/login` và welcome: +7,3% và
  +5,6%; trên nền tracing JIT vẫn thêm khoảng 8%.
- **FACT**, so với FrankenPHP 1.14.1, JIT bật ở cả hai:

  | Ô, bốn worker | PHP thường | PHP có JIT | PHP PGO và JIT |
  |---|---:|---:|---:|
  | `/login` C1 | 1,19 | 1,28 | 1,32 |
  | `/login` C16 | 1,29 | 1,30 | 1,41 |
  | welcome C1 | 1,35 | 1,22 | 1,38 |
  | welcome C16 | 1,32 | 1,30 | 1,47 |

  Cột đầu là cả hai bên không JIT. Bộ luyện PGO có trang welcome nhưng không có
  `/login`.
- **Rủi ro.** Dự án nhận trách nhiệm phát hành PHP: mỗi bản vá bảo mật của PHP
  phải build lại ngay. Nên là một tag Docker riêng, image thường giữ PHP chính
  thức. Chưa xét cho Windows, nơi người dùng tải PHP từ windows.php.net.

### 2.5 Phần của chính server

- **Build Hamster bằng PGO: không giữ.** Lần đo đầu dùng đúng các trang đã luyện:
  CPU của server giảm 12%, RPS `/login` +5%. FACT, đo lại trên trang không luyện:
  trang Laravel không nhanh hơn ngoài mức nhiễu (`/login` 0,997 lần RPS, welcome
  1,026), và giao thức không có trong bộ luyện chậm đi (HTTP/2 tốn thêm 5–10% CPU).
  Luyện đủ mọi giao thức thì static và PHP đơn giản bớt 6–16% CPU của server,
  nhưng mỗi bản phát hành phải build hai lần và chạy tải luyện trên ba nền tảng,
  gói Linux không còn build lại được giống hệt, và tính năng nào bị bỏ sót khi
  luyện sẽ chậm đi mà không ai biết.
- **hyper.** Bản 1.13 sửa một lỗi treo khi kết nối HTTP/2 đóng đúng lúc có request
  mới, nhưng cũng bỏ `Content-Length` của response có cả `Transfer-Encoding` trước
  khi proxy nhìn thấy. Hamster dựa vào dấu hiệu đó để đóng kết nối mơ hồ, và test
  của repo đã bắt được. Vì vậy PR #116 dừng ở hyper 1.12.0, cùng Tokio 1.54.2 và
  bytes 1.12.2. Muốn lên 1.13 phải cho proxy cách khác để biết.

## 3. Ổn định

### 3.1 Khởi động lại không rớt kết nối (đã vào `dev`, PR #115)

- Khi `systemctl restart` hoặc khi server chết, cổng đóng và kết nối mới bị từ
  chối cho tới khi app boot xong. Hamster giờ gửi cổng đang nghe cho systemd giữ
  ([FD store](https://systemd.io/FILE_DESCRIPTOR_STORE)); lần chạy sau nhận lại,
  nên kết nối mới đợi thay vì bị từ chối.
- **FACT**, 100 kết nối mới mỗi giây, app boot 1 giây, ba lần mỗi loại: restart
  từ 102–104 kết nối bị từ chối trong 580 xuống 0; `SIGKILL` từ 213–221 xuống 0.
  Lâu nhất 1,1 s và 2,2 s.
- Chưa gồm Docker và Windows: ở đó vẫn cần proxy phía trước hoặc nạp lại code
  tại chỗ, là cách đã có. Cloudflare giải bài toán này bằng cách truyền socket
  sang process mới ([ecdysis](https://blog.cloudflare.com/ecdysis-rust-graceful-restarts)),
  thư viện đó không có cho Windows.

### 3.2 Tìm chỗ chậm và lỗi trước người dùng (hướng 5)

- **Log request chậm.** php-fpm có `request_slowlog_timeout`, ghi lại PHP đang
  đứng ở đâu. Hamster chỉ biết request quá hạn, không biết vì sao. Đã làm
  (PR #119): `slow_request_ms` ghi đường dẫn, worker, thời gian đợi và thời gian
  PHP chạy của mỗi request quá ngưỡng.
- **Kiểm thử giao thức trong CI.** FACT: h2spec 2.6.0 ở chế độ chặt đạt 145/147
  với PHP và 142/147 với static; phần trượt là trả 400 thay vì đóng stream, mức
  thấp. FACT: 34 kiểu request HTTP/1.1 mơ hồ (nhập nhằng `Content-Length` và
  `Transfer-Encoding`) đều được xử lý đúng. Cả hai đã vào CI (`tests/h2spec.py` và test của proxy);
  [HTTP Garden](https://github.com/narfindustries/http-garden) so sánh nhiều
  server với nhau.
- **Mô phỏng tất định** (chạy server với đồng hồ, mạng và lỗi giả, tái lập theo
  một số ngẫu nhiên), như [S2 làm với Tokio](https://s2.dev/blog/dst). Hợp với
  phần quản lý worker, nơi lỗi thường do thứ tự sự kiện. Công sức vừa.

## 4. PHP nên dùng

- **PHP 8.5.14.** Bản này sửa 15 lỗ hổng, trong đó có JIT và OPcache. Tài liệu của
  repo còn ghi "8.5.12 trở lên"; nên nâng lên.
- **Chưa lên 8.6.** CLAIM: Laravel hiện tại chậm đi 24–32% trên 8.6 vì các cảnh
  báo deprecated, không phải vì engine
  ([bài đo](https://levelup.gitconnected.com/php-8-6-made-my-laravel-apps-30-slower-the-engine-didnt-93d57ffb0ba7)).
  Đo lại khi Laravel hỗ trợ xong.

## 5. Đã xem, không làm

| Hướng | Lý do |
|---|---|
| io_uring | Docker chặn theo mặc định ([seccomp](https://docs.docker.com/engine/security/seccomp/)); người dùng phải nới bảo mật |
| kTLS | Cần nạp module kernel bằng quyền root ([F5](https://www.f5.com/company/blog/nginx/improving-nginx-performance-with-kernel-tls)) |
| Function JIT | Đo được chậm hơn 11% ở `/login`, boot thêm 3 giây |
| PHP build không PIE | Đo được không lợi |
| Trang nhớ lớn cho code PHP | CLAIM: 1–2%, thêm RAM mỗi process ([php-src](https://github.com/php/php-src/pull/10301)) |
| TrueAsync, coroutine trong PHP | RFC cho 8.6 đã rút; API lịch đang bàn cho 8.7 ([RFC](https://wiki.php.net/rfc/async_scheduler_abi)). Hướng 2 giải cùng vấn đề ngay bây giờ |
| Dựng sẵn sandbox Octane lúc rảnh | INFERENCE: tối đa 10%, chỉ ở C1, rủi ro lẫn trạng thái giữa request |
| Một thread mỗi lõi, mimalloc, splice, ghi gộp | Đã đo ngày 22/12, không đủ lợi (`doc/research/MATURE_SERVERS_20261222.md`) |

## 6. Vì sao thứ tự này (trước quyết định ở mục 1)

1. Hướng 1 gần xong và có lợi cho mọi trang.
2. Hướng 2 trước hướng 3 vì giúp mọi app có DB mà không phải sửa code, và sửa
   điểm yếu lớn nhất về ổn định: hôm nay vài trang chậm đủ làm cả site đợi.
3. Hướng 3 lợi lớn nhất nhưng chỉ cho trang công khai và cần app khai báo.
4. Hướng 4 là cách duy nhất đã đo đưa các ô Laravel tới gần 1,5 lần, đổi lại là
   việc bảo trì kéo dài; nên quyết sau khi hướng 1 phát hành.
5. Hướng 5 làm xen kẽ, bắt đầu bằng h2spec trong CI.

## 7. Giới hạn của các số đo

VM bốn vCPU, client chạy cùng máy, C16 nếu không ghi khác, trung vị của 2–7 lần
chạy xen kẽ. Trong một đợt các lần chạy thường lệch 0–10%, một ô function JIT tới
40%, các ô so với FrankenPHP tới 19%. App thử là Laravel 12 mới tạo với Octane, không có DB thật: "đợi DB"
là một lần ngủ 20 ms. Kết quả trên app thật sẽ khác, nhất là tỉ lệ giữa thời gian
đợi và thời gian chạy.
