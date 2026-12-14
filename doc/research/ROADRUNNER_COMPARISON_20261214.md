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
- Chưa đo RoadRunner trên cùng máy với Hamster.
