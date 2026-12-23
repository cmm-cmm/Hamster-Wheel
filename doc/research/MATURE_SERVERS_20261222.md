# Học từ các server trưởng thành (22/12/2026)

Yêu cầu: tiếp tục tăng hiệu năng Hamster Wheel bằng cách đọc cách các dự án
trưởng thành xử lý đường nóng, rồi đưa vào những thay đổi có lợi nhất và ít rủi
ro nhất. Nhãn FACT là số đo hoặc điều đọc thấy trong mã nguồn; INFERENCE là suy
luận. Số liệu đầy đủ ở `doc/BENCHMARKS.md`, mục "Lessons from mature servers:
LTO and resolved Octane listeners (Linux, 2026-12-22)".

## 1. Kết luận

- Hai thay đổi vào `dev`:
  - **Build release với thin LTO và một codegen unit**, như các server Rust lớn.
    CPU của Hamster (server cộng worker) giảm 2–13% trên các ô không phải
    Laravel, không đổi hành vi.
  - **Resolve sẵn listener của Octane lúc boot.** Bộ phát sự kiện của Laravel
    dựng lại callable của mỗi listener dạng tên class ở mỗi lần phát; với khoảng
    40 listener của `RequestReceived` việc đó tốn khoảng 45 µs mỗi request.
    CPU của Hamster cho một request Laravel giảm 10–14%.
- Laravel so với FrankenPHP: 1,15–1,25x trước, 1,19–1,35x sau (cùng đợt đo).
  Vẫn dưới 1,5x. Phần còn lại là việc Laravel và Octane tự làm trong PHP, giống
  hệt trên cả hai server.
- Stream 1 MiB: 1,28x trước, 1,33x sau, nằm trong nhiễu. `perf` xác nhận lại kết
  luận ngày 22/12: server gần như chỉ còn copy dữ liệu vào socket trong kernel.
- Đã thử và không giữ: mimalloc làm global allocator (nhanh hơn tối đa 7% ở C32
  nhưng RSS của server từ 8 lên 18 MiB).

## 2. Đọc mã nguồn

Các repo được clone ngày 22/12/2026 (bản mới nhất của nhánh mặc định):
`php/frankenphp`, `laravel/octane`, `swoole/swoole-src`, `nginx/unit`,
`hyperium/hyper`. RoadRunner đã được đọc ở
`doc/research/ROADRUNNER_COMPARISON_20261214.md`.

### 2.1 FrankenPHP

- FACT: `worker.go` `handleRequest` thử đẩy request vào kênh riêng của từng
  thread PHP trước (`thread.requestChan`, không chặn), chỉ khi tất cả bận mới
  xếp vào kênh chung `worker.requestChan`; thread PHP tự kéo request từ một
  trong hai kênh (`threadworker.go` `waitForWorkerRequest`).
- FACT: mỗi lần PHP ghi ra (`go_ub_write`) là một lần gọi từ C sang Go rồi
  `ResponseWriter.Write`; `fastcgi_finish_request` được hỗ trợ, nên Octane trên
  FrankenPHP cũng trả lời trước rồi mới dọn dẹp.
- FACT: stub `frankenphp-worker.php` của Octane mặc định khởi động lại worker
  sau 1.000 request (`MAX_REQUESTS`); benchmark của Hamster đã đặt giá trị này
  thật lớn để so sánh công bằng.
- Đối chiếu Hamster: cùng mô hình "ưu tiên giao thẳng cho worker rảnh, còn lại
  vào hàng đợi" đã có (`dispatch_direct`, stash các worker rảnh, giao job kế tiếp
  trong lúc PHP còn dọn dẹp). Không có gì để học thêm ở đây.

### 2.2 Laravel Octane

- FACT: `Worker::handle` clone ứng dụng, phát `RequestReceived` qua event
  dispatcher của Laravel (`ApplicationGateway`), chạy kernel, phát
  `RequestHandled`, trả lời, rồi `terminate` và phát `RequestTerminated`.
- FACT: `OctaneServiceProvider` đăng ký mọi listener của `octane.listeners`
  bằng tên class, và bind phần lớn chúng là singleton (`bindListeners`).
- FACT: `Illuminate\Events\Dispatcher::createClassListener` dựng closure mới ở
  mỗi lần phát; khi gọi, `createClassCallable` kiểm tra `ShouldQueue` bằng
  reflection, hỏi container lấy instance, rồi kiểm tra after-commit.
- FACT, đo trên app thử (Laravel 12.77, Octane, PHP 8.5.13 NTS, cùng một CPU,
  10.000 request, ba lần xen kẽ): phát `RequestReceived` tốn 139–141 µs qua
  dispatcher, 95–97 µs khi listener của Octane đã là callable dựng sẵn.
- INFERENCE: kết quả của các bước đó không đổi giữa các request với listener của
  Octane (singleton, không queue, không after-commit), nên làm một lần lúc boot
  là tương đương. Đây là thay đổi ở mục 3.2.

### 2.3 Swoole

- FACT: ở chế độ process, reactor thread và worker process trao đổi qua Unix
  socket dạng datagram, mỗi gói tối đa 8 KiB (`SW_IPC_MAX_SIZE` 8192 trong
  `include/swoole_config.h`); payload lớn bị chia nhỏ. Kết nối được gán cho
  worker theo fd (`dispatch_mode` mặc định `DISPATCH_FDMOD`).
- Đối chiếu Hamster: pipe 256 KiB cho frame nhỏ, socket cho payload lớn, file
  dùng chung và ring FFI cho stream (Linux) đều rộng hơn 8 KiB. Gán theo kết nối
  khiến một kết nối bận giữ một worker; Hamster giao cho worker rảnh bất kỳ, tốt
  hơn cho tail latency. Không học.

### 2.4 nginx Unit

- FACT: router và process ứng dụng dùng chung các vùng bộ nhớ 10 MiB chia thành
  chunk 16 KiB (`PORT_MMAP_DATA_SIZE`, `PORT_MMAP_CHUNK_SIZE` trong
  `src/nxt_port_memory_int.h`); PHP chạy trong process ứng dụng qua SAPI riêng
  (`src/nxt_php_sapi.c`).
- Đối chiếu Hamster: ring FFI của stream đã là bộ nhớ dùng chung theo cùng ý.
  Với response nhỏ, đo ở mục 3 cho thấy chi phí là đánh thức process, không phải
  copy, nên bộ nhớ dùng chung cho response nhỏ không có lợi.

### 2.5 hyper và các server Rust

- FACT: hyper tự chọn `writev` khi transport hỗ trợ (đã dùng). Hamster không có
  `[profile.release]`, tức build với 16 codegen unit và không LTO, trong khi
  các server Rust lớn thường build với LTO và một codegen unit, nhiều dự án dùng
  mimalloc hoặc jemalloc.
- Đây là thay đổi ở mục 3.1, và phép thử mimalloc ở mục 4.

## 3. Đo trên Hamster

Máy: VM 4 vCPU, 15 GiB. FrankenPHP 1.14.1 với PHP 8.5.13 ZTS (image chính thức),
oha 1.17.0. Worker của Hamster dùng PHP 8.3.6 cho các ô worker và PHP 8.5.13 NTS
(image `php:8.5.13-cli`) cho Laravel. Nhiễu: cùng một server, cùng ô, giữa hai
đợt đo lệch tới 8% (FrankenPHP `/login` C1: 765 rồi 828 RPS); trong một đợt ba
lần chạy lệch tới 20–30% ở các ô C32.

**Server dành CPU vào đâu.** `perf` (cpu-clock, call graph) trên process server:

- FACT, worker hello W4 C32: khoảng 20% mẫu là `_raw_spin_unlock_irqrestore`
  bên trong `anon_pipe_write` (đánh thức PHP) và `sock_def_readable` (đánh thức
  client), 9% là `finish_task_switch`; mã của Hamster, hyper và tokio cộng lại
  chỉ vài phần trăm.
- FACT, stream 1 MiB: 32% mẫu là `_copy_from_iter` (copy vào socket), 15% đánh
  thức, `memmove` ở user space 1%.
- INFERENCE: phần còn lại của server chủ yếu là chi phí đánh thức một process
  khác, đặc biệt đắt trên máy ảo. Giảm thêm cần ít lần đánh thức hơn (mục 5),
  không phải mã nhanh hơn.

**Một request Laravel làm gì ngoài PHP.** `strace -c` trên một worker, 2.980
request `/login`: mỗi request 1 `read`, 2 `write` (response và CLEANUP_DONE),
1 `getcwd` (khôi phục thư mục làm việc), 1 `access` (kiểm tra chế độ bảo trì
của Laravel) và 6 `getrandom` (session, CSRF, mã hóa cookie của Laravel). Không
còn system call nào của Hamster để cắt.

## 4. Đã thử, không giữ

| Thử | Kết quả | Quyết định |
|---|---|---|
| mimalloc làm global allocator, trên bản LTO | RPS -4% đến +7% (tốt nhất ở `not_found` C32 và hello W4 C32), RSS của server 8 → 18 MiB ở mọi ô | Không giữ: RAM thấp là một ưu thế của Hamster, lợi ích chỉ ở ô C32 |

## 5. Đề xuất tiếp

1. **Runtime một thread mỗi lõi (như Actix, hoặc Pingora khi tắt work
   stealing): đã thử gián tiếp, không làm.** Chạy server với một luồng runtime
   thay vì hai (mặc định trên máy này) loại bỏ hoàn toàn việc đánh thức giữa
   các luồng runtime: CPU mỗi request chỉ giảm 3–4% (hello W4 C32 46,3 → 44,4
   µs; Laravel `/login` C16 1.043 → 1.007 µs), trong khi một luồng không phục
   vụ nổi ô hello C32 (ít hơn 35% request). Mô hình một thread mỗi lõi vì thế
   lợi tối đa khoảng 3–4%, dưới ngưỡng 10% đặt ra, mà thêm rủi ro cân bằng tải.
2. **Đo ô stream 1 MiB với client ở máy khác** (hoặc ít nhất ở CPU riêng và
   network namespace riêng). Trên loopback, phần việc nhận của client bị tính
   vào server, nên ô này đo giới hạn của host hơn là của server.
   Min không có máy thứ hai (22/12/2026): các đợt sau dùng chế độ chia CPU
   `--pin` của `benchmarks/frankenphp_linux.py` làm cách đo gần nhất.
3. **Laravel:** phần còn lại nằm trong kernel của Laravel (khoảng 465 µs cho
   `/login`) và `terminate` (khoảng 114 µs), như nhau trên mọi server. Một hướng
   có thể làm là tài liệu hướng dẫn người dùng bật `route:cache`, `config:cache`,
   `view:cache` và bỏ listener Octane không dùng; cả hai server đều hưởng lợi
   như nhau nên không đổi tỉ lệ.
4. **RoadRunner (đo lại 22/12, sau PR #99):** mọi ô từ 1,62x trở lên, trừ
   static 22 B C32 khi dùng chung CPU: 1,32x (ngày 21/12: 1,20x). Ở ô đó
   Hamster tốn 14 µs CPU mỗi request, RoadRunner 29; khi chia CPU riêng là
   2,63x. INFERENCE: ô này bị giới hạn bởi client chạy chung bốn vCPU.

Câu hỏi về `GET /index.html/` trả 404 không liên quan đến đợt này và vẫn để
nguyên.

## 6. Cách mới tự thử (22/12, chiều)

Min: "Nếu đã không tìm ra cách để cải thiện thì chúng ta tự nghiên cứu ra cách
mới". Số liệu ở `doc/BENCHMARKS.md`, mục "New methods tried for the cells under
1.5x".

| Ý tưởng | Kết quả | Quyết định |
|---|---|---|
| Gom báo CLEANUP_DONE vào lần ghi response kế tiếp, để server chỉ thức một lần mỗi request | Đúng một `write` mỗi request thay vì hai, nhưng RPS 3.598 so với 3.617 và CPU 1.024 so với 1.016 µs (C16, năm lần) | Không giữ |
| Bớt đánh thức giữa các luồng runtime | Một luồng tiết kiệm khoảng 36 µs mỗi request Laravel, nhưng ô hello C32 mất 35% | Không đổi mặc định |
| Gom ghi cho stream 1 MiB | Đã chỉ còn khoảng 3 `writev` và 1 lần đọc ring cho mỗi MiB | Không còn gì để gom |
| Gửi không copy (`MSG_ZEROCOPY`, `splice`) | Trên loopback kernel vẫn copy vào socket nhận; `splice` đo +2,5% hôm 20/12 | Không làm |
| Dời GC của PHP ra ngoài request | 0 lần GC tự động trong 4.000 request `/login` | Không có gì để dời |
| Bỏ qua listener dọn dẹp của Octane khi trạng thái không đổi | Đắt nhất 11–25 µs mỗi listener, nhưng đó là phần cách ly giữa các request | Không làm, rủi ro rò rỉ trạng thái |

Kết luận: phần của Hamster trong một request Laravel còn khoảng 200 trên
1.020 µs; kể cả bỏ hết cũng chỉ khoảng 1,6x theo CPU, và các cách trên không
bớt được phần đó. Ô stream 1 MiB và ô static C32 so với RoadRunner bị giới
hạn bởi kernel và bởi client chạy chung bốn vCPU.
