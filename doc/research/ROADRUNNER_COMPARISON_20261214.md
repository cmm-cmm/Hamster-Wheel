# RoadRunner và Hamster: so sánh kiến trúc và những gì nên học (14/12/2026)

RoadRunner là PHP application server gần Hamster nhất về kiến trúc. Cả hai giữ
một pool tiến trình PHP CLI chạy lâu dài, mỗi worker xử lý một request một lúc,
nói chuyện với server qua pipe bằng frame nhị phân.

Tài liệu này ghi lại các điểm khác biệt, những gì Hamster nên học, và quyết định
cho từng điểm. Trang docs.roadrunner.dev không truy cập được từ môi trường đo
(lỗi DNS), nên mọi dữ kiện dưới đây lấy từ docs và mã nguồn trên GitHub, clone
ngày 14/12/2026. Các nguồn:

- [roadrunner-server/roadrunner](https://github.com/roadrunner-server/roadrunner), v3.4.0, phát hành 11/12/2026: CHANGELOG.
- [roadrunner-server/docs](https://github.com/roadrunner-server/docs) tại `64097c0`: `php/pool.md`, `php/worker.md`, `http/http.md`, `http/static.md`, `http/sendfile.md`, `http/resp-streaming.md`.
- [roadrunner-server/pool](https://github.com/roadrunner-server/pool) tại `f8f3118`: `worker/worker.go`, `worker_watcher/container/channel/vec.go`, `state/process/state.go`, `process/isolate.go`.
- [roadrunner-server/http](https://github.com/roadrunner-server/http) tại `a54cab3`: `handler/request.go`, `handler/uploads.go`, `config/config.go`.
- [roadrunner-server/goridge](https://github.com/roadrunner-server/goridge): `pkg/frame/frame.go`.
- [roadrunner-php/http](https://github.com/roadrunner-php/http) và [roadrunner-php/goridge](https://github.com/roadrunner-php/goridge).

Nhãn FACT là điều đọc được trực tiếp trong nguồn; INFERENCE là suy luận.
Chưa có phép đo nào so sánh hai server trên cùng máy.

## 1. Phần giống nhau

| | RoadRunner | Hamster |
|---|---|---|
| Server | Go | Rust (tokio, hyper) |
| Worker | Tiến trình PHP CLI chạy lâu dài, mỗi lúc một request | Giống vậy |
| Kênh giao tiếp | Goridge: pipe (mặc định), TCP, Unix socket | Pipe; prefork dùng Unix socket |
| Frame | Header 12 byte, CRC32 trên header; ngữ cảnh request là protobuf (PHP tự nhận ra nếu là JSON), body tách riêng | Frame nhị phân riêng, giao thức v3 |
| Chọn worker | Channel Go chứa worker rảnh; request chờ tối đa `allocate_timeout` (mặc định 60s), hết hạn thì lỗi `NoFreeWorkers` | Hàng đợi FIFO các worker rảnh, `queue_capacity`, trả 503 khi đầy |
| Laravel | Octane có driver RoadRunner chính thức | Adapter `laravel_worker.php` của Hamster |

## 2. Phần khác nhau

**Body request.** FACT:
- RoadRunner đọc toàn bộ body trong Go (`io.ReadAll`). `max_request_size` mặc định là 1.000 MB.
- Form được phân tích trong Go và gửi sang PHP dưới dạng JSON; file upload được ghi ra file tạm trong Go trước khi PHP chạy.
- Hamster giới hạn body từ 1 KiB đến 6 MiB, có ngân sách bộ nhớ chung `max_body_memory` cho mọi body, và gửi nguyên body thô để PHP tự phân tích.

INFERENCE: cách của RoadRunner giúp PHP nhẹ việc khi xử lý upload, nhưng giới hạn bộ nhớ lỏng hơn nhiều so với Hamster.

**Pipe.** FACT: mã nguồn của pool và goridge không có `F_SETPIPE_SZ`. INFERENCE: body lớn của RoadRunner đi qua pipe 64 KiB mặc định, đúng giới hạn mà Hamster đã gỡ ngày 14/12 (PR #52).

**Vòng đời worker.** Bảng dưới liệt kê tùy chọn của RoadRunner và tùy chọn tương ứng ở Hamster.

| RoadRunner | Ý nghĩa | Hamster |
|---|---|---|
| `max_jobs` | Tái khởi động worker sau N request | `max_requests` |
| `supervisor.ttl` (mềm) | Tuổi tối đa của worker | `max_worker_age` |
| `supervisor.exec_ttl` (cứng) | Thời gian tối đa của một request, quá thì kill worker | `request_timeout` |
| `supervisor.max_worker_memory` (mềm, MB) | RSS của worker, đo bằng gopsutil sau mỗi `watch_tick` (mặc định 5s) | **Chưa có** |
| `supervisor.idle_ttl` (mềm) | Thời gian rảnh tối đa sau lần dùng đầu tiên | **Chưa có** |
| `dynamic_allocator` | Tự thêm worker khi tải tăng, tối đa 2.048 | Chưa có, có chủ đích (xem mục 3) |
| `pool.debug` | Mỗi request một worker mới | Chưa có |
| Không có | Boot ứng dụng một lần rồi fork ra các worker | `prefork` |
| Không có | Trả response trước khi chạy phần dọn dẹp | `respond_before_cleanup` |
| Worker nằm trong process group riêng | Giữ worker không sống sót khi server chết | Job Object (Windows), `PR_SET_PDEATHSIG` và EOF trên stdin (Linux) |

**Phạm vi sản phẩm.** FACT:
- Ngoài HTTP, RoadRunner có jobs/queue (AMQP, Kafka, SQS, NATS, Redis…), gRPC, KV, Temporal, Centrifuge, metrics, và RPC từ PHP gọi ngược vào Go.
- Phần HTTP của họ có: HTTP/3, h2c, ACME; **nhận** FastCGI từ nginx; middleware JWT (mới trong 3.4.0); X-Sendfile; streaming response kèm phản hồi 1xx như 103.
- Hamster tập trung làm web/application server:
  - Static của Hamster sâu hơn hẳn: containment trên handle đã mở, conditional request, range, file nén sẵn. Static của RoadRunner là một middleware đơn giản, ETag là tùy chọn.
  - Hamster có reverse proxy, proxy WebSocket, và **gọi** FastCGI tới php-fpm.

## 3. Những gì nên học, và quyết định

1. **Tái khởi động theo bộ nhớ (`max_worker_memory`): làm.**
   - Đây là biện pháp chống rò rỉ bộ nhớ mà người chạy Laravel cần nhất, và Hamster chưa có.
   - Giới hạn mềm: request đang chạy được hoàn tất, worker được thay sau đó.
   - Dùng lại cơ chế tái khởi động lần lượt từng slot sẵn có của `max_requests` và `max_worker_age`.
2. **Tái khởi động worker rảnh quá lâu (`max_idle_time`): làm.**
   - Rẻ, và đi chung được với cơ chế trên.
   - PHP hiếm khi trả lại bộ nhớ đã cấp cho hệ điều hành, nên một worker từng xử lý request nặng rồi rảnh vẫn giữ bộ nhớ đó.
3. **X-Sendfile: làm, dạng opt-in theo location.**
   - PHP chỉ trả header, Hamster tự gửi file và worker được giải phóng ngay.
   - Đường dẫn trong header phải nằm trong một thư mục gốc cấu hình riêng và đi qua cùng kiểm tra containment trên handle đã mở như static.
   - Không tin đường dẫn tuyệt đối do PHP gửi.
4. **103 Early Hints: chưa làm được.**
   - FACT: hyper 1.11.1 chỉ có API nhận phản hồi 1xx ở phía client (`on_informational`); phía server không có cách gửi 103 trước response chính.
   - Làm sẽ phải tự ghi lên socket bên ngoài hyper hoặc vá hyper. Để lại cho đến khi hyper hỗ trợ.
5. **Tự co giãn số worker: giữ quyết định để sau 1.0.**
   - `doc/ROADMAP_0_5_TO_1_0.md` đã xếp việc này sau 1.0, vì còn thiếu dữ liệu tải thực tế để chứng minh lợi ích lớn hơn chi phí boot và churn.
   - RoadRunner có tính năng này không làm thay đổi lập luận đó.
6. **Không học:**
   - Phân tích form và upload trong server: Hamster giữ body thô có giới hạn, để PHP và framework tự phân tích.
   - Giới hạn body 1 GB mặc định.
   - Jobs, gRPC, KV: ngoài hợp đồng 1.0.

## 4. Trạng thái

- Mục 3.1 và 3.2: đã làm, khóa `php.max_worker_memory` (byte, Linux và Windows; đọc `VmRSS` hoặc working set sau request, tối đa một lần mỗi giây) và `php.max_idle_time` (giây; chỉ áp dụng cho worker đã từng phục vụ). Lý do tái khởi động là `MaxMemory` / `MaxIdle`. Khi tắt, A/B `linux_http.py php` không thấy khác biệt đo được (`doc/BENCHMARKS.md`).
- Mục 3.3: đã làm, khóa `php.sendfile_root`. Khác RoadRunner ở ba điểm: đường dẫn tuyệt đối chỉ được chấp nhận khi nằm dưới thư mục gốc (rồi vẫn đi qua kiểm tra containment trên handle), luật truy cập của host và chặn mã nguồn PHP vẫn áp dụng, và Hamster tự đặt header request `X-Sendfile-Type` để Symfony/Laravel dùng được.
- Hành vi chi tiết ở `doc/PHP_WORKER.md` và `doc/CONFIGURATION.md`.
- Ngày 19/12/2026 đã đo RoadRunner 3.5.0 cùng máy với Hamster và FrankenPHP (`benchmarks/frankenphp_linux.py --roadrunner`): ô static, worker và nén. Kết quả ở `doc/BENCHMARKS.md`, mục "Hamster, FrankenPHP and RoadRunner on one host".
- Mục 5 (đọc mã nguồn): sd_notify đã làm; streaming response, PROXY protocol, dynamic allocator và bảng từng worker được ghi lại làm ứng viên sau 1.0, chờ chủ dự án quyết định.

## 5. Đọc mã nguồn bốn repo (bổ sung 14/12/2026)

Phần này đọc trực tiếp mã nguồn, clone ngày 14/12/2026:

- [goridge](https://github.com/roadrunner-server/goridge) tại `c1a64ff` (09/12/2026);
- [pool](https://github.com/roadrunner-server/pool) tại `f8f3118` (v2.1.0);
- [http](https://github.com/roadrunner-server/http) tại `f1717b3` (14/12/2026);
- [roadrunner](https://github.com/roadrunner-server/roadrunner) tại `cb72c27` (13/12/2026).

Mục 1–4 ở trên dựa chủ yếu vào docs. Dưới đây là những gì mã nguồn cho thấy thêm, kèm quyết định cho từng điểm.

### 5.1 Giao thức và đường đi của một request

**Khung goridge** (`pkg/frame/doc.go`, `internal/receive.go`, `internal/send.go`). FACT:
- Header 12 byte gồm:
  - version và độ dài header;
  - flags chọn codec;
  - độ dài payload (uint32);
  - CRC32 của 6 byte đầu;
  - 2 byte bit điều khiển luồng: STREAM, STOP, PING, PONG.
- Nhận frame bằng hai lần `io.ReadFull`: header, rồi payload đọc thẳng vào bộ đệm lấy từ pool.
- Gửi frame bằng một `write`, hoặc `writev` cho header và payload.
- CRC sai thì đọc thêm tối đa 2 giây để đưa phần rác vào thông báo lỗi.
- Có so khớp riêng chuỗi `"Could not op"` (PHP không mở được file script).

Hamster, đã có từ trước:
- Adapter nhân bản stdout thành kênh giao thức riêng và chuyển fd 1 về `/dev/null` sau bootstrap (`doc/PHP_WORKER.md`). Output của ứng dụng không thể lọt vào kênh giao thức, nên CRC không có gì để bắt.
- strace đếm được mỗi request một `read` và một `write` trên pipe (`doc/BENCHMARKS.md`, 14/12).

**Quyết định:** không học.

**Pool bộ đệm theo bậc** (`pkg/frame/pool.go`). FACT:
- 7 `sync.Pool`: 4K, 16K, 64K, 256K, 1M, 5M, 10M.
- Payload lớn hơn 10 MB được cấp phát riêng và không trả về pool.

Hamster:
- Từ `654aa44`, giá trị header và body của response dùng chung bộ đệm của frame (`Bytes`). Bộ đệm sống đến khi hyper gửi xong, nên không thể trả về pool sớm hơn.
- Callgrind đếm 16 lần cấp phát mỗi request trang web, còn lại phần lớn là của hyper và tokio.

**Quyết định:** không học. Zero-copy đã loại bớt những bản sao mà pool vốn để tiết kiệm.

**Exec có timeout** (`worker/worker.go`). FACT:
- Khi có `exec_ttl`, mỗi request tạo một goroutine và một channel lấy từ pool.
- Hết hạn thì kill worker.

Hamster dùng `tokio::time::timeout` trên chính task của worker, không tạo thêm task. **Quyết định:** không học.

**Gửi lại request** (`pool/static_pool/pool.go`). FACT:
- `goto begin` chỉ chạy trong hai trường hợp, đều trước khi PHP chạy request:
  - worker chưa ở trạng thái Ready (`errors.Retry`);
  - worker trả về context `"stop"` với body rỗng, tức là từ chối request.
- Lỗi mạng, `exec_ttl` và lỗi khác không được gửi lại.

Ngữ nghĩa này trùng với quy tắc never-retry của Hamster: chỉ được gửi lại khi chứng minh được worker chưa nhận request (`try_wait` trước khi ghi). **Quyết định:** không cần đổi.

### 5.2 Vòng đời worker

**Supervisor** (`pool/static_pool/supervisor.go`). FACT:
- Cứ mỗi `watch_tick` (mặc định 5 giây), duyệt mọi worker và đọc bộ nhớ bằng gopsutil.
- Worker vượt giới hạn mà đang bận thì bị đánh dấu `Invalid` và thay sau request.

Hamster kiểm tra ngay sau mỗi request, tối đa một lần mỗi giây, nên không phải đợi đến nhịp quét kế tiếp. **Quyết định:** giữ cách của Hamster.

**Thay worker** (`worker_watcher/worker_watcher.go`, `worker/worker.go`). FACT:
- `Release` gọi `Stop()`: gửi lệnh stop, chờ tối đa 10 giây rồi kill.
- Worker thay thế chỉ được tạo sau khi tiến trình cũ đã thoát (`wait` → `Allocate`).
- Nếu tạo lại thất bại và số worker về 0, chương trình `panic`.

Hamster:
- Thay lần lượt từng slot, có backoff.
- Pool thiếu worker thì `/ready` báo trạng thái suy giảm thay vì làm sập tiến trình.

**Quyết định:** giữ cách của Hamster.

**Dynamic allocator** (`pool/static_pool/dyn_allocator.go`, `pool/config.go`). FACT, mặc định:
- chỉ kích hoạt sau khi một request đã chờ hết `allocate_timeout` (60 giây) mà không có worker rảnh;
- mỗi đợt thêm tối đa `spawn_rate` = 5 worker, giới hạn một đợt mỗi giây;
- tối đa 10 worker thêm;
- thu hồi theo lô sau `idle_timeout`.

INFERENCE: tăng worker chỉ phản ứng khi đã có request chờ trọn timeout, nên với mặc định, mở rộng bắt đầu sau 60 giây chờ.

**Quyết định:**
- Vẫn để sau 1.0 như roadmap.
- Nếu làm, tín hiệu nên là độ sâu hàng đợi hoặc thời gian chờ, không phải một request hết hạn.

### 5.3 HTTP

**Streaming response** (`worker.go` `StreamIter`/`StreamCancel`, `static_pool/stream.go`, `handler/handler.go`). FACT:
- Frame có cờ STREAM được ghi ra và `Flush` ngay.
- Ghi ra client lỗi thì gửi bit STOP cho worker và chờ worker kết thúc luồng, giới hạn bởi `stream_timeout` (mặc định 1 phút).

Hamster:
- Frame PART/LAST_PART cần biết trước tổng độ dài body.
- `StreamedResponse` bị gom thành một frame (`doc/PHP_WORKER.md`).
- Vì vậy SSE và trả token kiểu LLM chưa chạy được qua worker; FastCGI và proxy thì chạy được.

**Quyết định:** đề xuất sau 1.0, chủ dự án quyết định, vì 0.9 đã khóa tính năng. Thiết kế cần:
- frame chunk, frame kết thúc và frame hủy;
- timeout cho luồng tách khỏi `request_timeout`;
- backpressure qua channel sẵn có;
- giữ nguyên at-most-once.

**PROXY protocol v1/v2** (`servers/proxyprotocol/proxyprotocol.go`). FACT:
- Bọc listener bằng `pires/go-proxyproto`.
- Bắt buộc `trusted_proxies`, `read_header_timeout` mặc định 5 giây, chỉ chấp nhận TCP4/TCP6.

Hamster chưa có. Hamster đã tin header forwarded từ proxy tầng 7 đáng tin, nhưng sau load balancer tầng 4 (AWS NLB, HAProxy chế độ TCP) thì mất IP client.

**Quyết định:** ứng viên sau 1.0. Đây là bề mặt phân tích mới trên mọi kết nối, cần fuzz và review bảo mật trước.

**Các điểm còn lại.** FACT:
- RoadRunner trả 500 kèm header `X-No-Workers` khi hết worker; Hamster trả 503, đúng hơn cho load balancer.
- RoadRunner chỉ chuyển `RemoteAddr`; việc tin `X-Forwarded-For` để cho PHP. Hamster quyết định IP client ngay trong server (`doc/APPLICATION_REQUEST_METADATA.md`).
- Timeout HTTP/1 của RoadRunner (`servers/http11/http.go`): đọc và ghi 5 phút, đọc header 5 phút, giữ kết nối rảnh 1 giờ. Của Hamster chặt hơn.
- 103 Early Hints dùng `WriteHeader(1xx)` của `net/http`. Hamster vẫn bị chặn ở hyper (mục 3.4).

**Quyết định:** không học.

### 5.4 Vận hành

**sd_notify** (`roadrunner/internal/sdnotify`). FACT:
- `READY=1` sau khi phục vụ, `STOPPING=1` khi dừng.
- Watchdog bật theo cấu hình.

**Đã làm** ở `fc56dfe` (`src/sd_notify.rs`). Hamster thêm:
- `RELOADING=1` và `READY=1` quanh reload, `STATUS`, `MAINPID`;
- gỡ `NOTIFY_SOCKET` khỏi môi trường worker;
- chạy watchdog theo `WATCHDOG_USEC` do systemd đặt.

Unit đóng gói chuyển sang `Type=notify`. Kiểm chứng trên systemd 255:
- `start` chờ pool boot xong, 3,07 giây so với 0,06 giây trước đây;
- `start` thất bại khi pool không boot được, trước đây vẫn báo thành công;
- watchdog khởi động lại server bị đóng băng.

Chi tiết ở `doc/LINUX_PACKAGING.md`.

**Bảng từng worker** (`internal/cli/workers/render.go`). FACT: `rr workers` in PID, trạng thái, số request, bộ nhớ, CPU% và thời điểm tạo của từng worker.

Hamster:
- `--control status` chỉ có trên Windows (named pipe).
- Trên Linux, metrics chỉ có số worker theo trạng thái của từng pool.

INFERENCE: từ khi có `max_worker_memory`, bộ nhớ của từng worker là thứ người vận hành cần nhìn thấy.

**Quyết định:** ứng viên nhỏ cho 1.x, chẳng hạn một gauge bộ nhớ theo slot. Cần chủ dự án đồng ý vì tên metric thuộc bề mặt ổn định đề xuất trong `doc/RELEASE_1_0_READINESS.md`.
