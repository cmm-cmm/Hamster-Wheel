# Đánh giá kiến trúc I/O — đối chiếu với số liệu (14/12/2026)

Tài liệu này kiểm chứng một bản đề xuất (không có trong repo) chọn "I/O
Architecture & Optimization" làm chủ đề cho một bản 0.10.0. Mỗi nhận định của
bản đề xuất được đối chiếu với `doc/BENCHMARKS.md` và roadmap. Các khoảng trống
đo được trên Linux đã được đo bổ sung, và một điểm nghẽn tìm ra trong lúc đo đã
được sửa. Nhãn FACT là số liệu đo được; INFERENCE là suy luận từ số liệu.

## 1. Kết luận

- Hướng chung đúng: phần lớn dư địa còn lại nằm ở filesystem, IPC và payload
  lớn, không phải ở HTTP core.
- Không mở bản 0.10. `doc/ROADMAP_0_5_TO_1_0.md` đi thẳng từ 0.9 lên 1.0 và
  xếp io_uring, shared memory, sendfile/TransmitFile/mmap và cache file vào
  nhóm sau 1.0. Việc I/O có số đo và nằm trong hợp đồng 1.0 ("secure
  bounded-memory static serving") được làm trong 0.9.x; phần còn lại giữ ở
  nhóm R&D sau 1.0.
- Đợt đo này tìm ra và sửa một điểm nghẽn mà bản đề xuất chưa thấy: file
  tĩnh lớn hơn 64 KiB đi qua blocking pool một lần cho mỗi 128 KiB (mục 4).

## 2. Nhận định khớp với số liệu

| Nhận định | Số liệu |
|---|---|
| Static trên Windows là nút thắt lớn nhất | FACT, cùng máy cùng đợt (14/12): static 22 B C32 11.246 RPS, 264 µs CPU/request; PHP worker hello W4 C32 37.142 RPS, 127 µs. |
| Payload lớn đáng ưu tiên | FACT: POST 1 MiB trên Windows tốn 2.281 µs CPU/request sau bản sửa ngày 14/12 (trước đó 4.140 µs). Trên Linux (mục 4): khoảng 600 µs CPU phía Hamster cho mỗi chiều 1 MiB. |
| Async không phải lúc nào cũng nhanh hơn | FACT (12/12): bỏ bước chuyển việc sang blocking pool đã nâng static 22 B C32 từ 48.132 lên 102.293 RPS trên cùng một đợt. |
| Inline I/O có rủi ro khi file chưa có trong cache hoặc ổ chậm | Code đã giới hạn rủi ro này: `static_io = "auto"` chỉ chạy inline trên filesystem cục bộ của Linux. Phép đo cold mới nằm ở mục 4. |

## 3. Bốn chỗ cần sửa

**3.1. Con số 6,86× ghép hai đợt đo.** Chuỗi 14.909 → 61.490 → 102.293 lấy từ
hai đợt A/B khác nhau. Cùng một bản build "một blocking task" đo được 61.490
RPS ở đợt đầu và 48.132 RPS ở đợt sau; hai đợt lệch nhau 28%, trong khi máy
này vốn dao động ±15%. Cách viết đúng là nêu tỉ lệ trong từng đợt: gộp thành
một blocking task 4,1× (14.909 → 61.490), chạy inline 2,1× (48.132 → 102.293).

**3.2. IPC không phải là "bất lợi so với FrankenPHP".** FACT (13/12): trên mọi
ô worker, Hamster nhanh hơn FrankenPHP 1.12.0 từ 1,5 đến 2,0× trong cả hai lần
đo. FACT (12/12): ở W4 C32, Hamster tốn 60 µs CPU/request, FrankenPHP 126 µs.
Laravel hòa vì thời gian nằm trong framework. Bảng 27/28/23/10 µs (server
user, server kernel, PHP user, PHP kernel) lấy đúng trung điểm, nhưng là số
trước khi `protocol.php` được tối ưu cùng ngày; sau tối ưu, PHP user còn 14–17
µs. Cách hiểu đúng: chi phí kernel là giới hạn của chính Hamster, không làm
Hamster thua FrankenPHP.

Phía PHP gần như không còn system call nào để cắt: FACT, `strace` cho thấy mỗi
request `/hello` chỉ có một `poll`, một `recvfrom` và một `sendto`. INFERENCE:
shared memory vẫn cần một lần đánh thức process, nên chỉ có lợi rõ với payload
lớn. Payload lớn cũng là chỗ mục 4 tìm ra giới hạn của pipe.

**3.3. Windows không bắt đầu từ con số không.** Cuộc điều tra 0.0.2-P3 đã kết
luận tranh chấp filesystem trên Windows là nguyên nhân chính, còn bước chuyển
việc sang Tokio chỉ là phụ. Containment dựa trên handle đã mở cũng đã có trên
Windows. `doc/WINDOWS_STATIC_PROFILING.md` có sẵn quy trình WPR/WPA, nhưng chưa
ai thật sự đọc file ETL nào. Bước tiếp theo vì thế là chạy theo đúng tài liệu
đó, không phải liệt kê lại các ứng viên.

**3.4. Dư địa của static Linux với file nhỏ đã thấp.** FACT (13/12): static 22
B đạt khoảng 111–122k RPS ở C32, trong khi mức trần của HTTP stack (handler
`not_found`) là 184k; Hamster đã nhanh hơn FrankenPHP 1,9× ở ô này.
`sendfile`, `TransmitFile` và `mmap` không có tác dụng gì với file 22 B. Trước
đợt đo này cũng chưa có benchmark nào cho file lớn, mà đó lại chính là nơi có
dư địa (mục 4).

## 4. Đo bổ sung trên Linux (14/12)

Script mới: `benchmarks/linux_io.py` (nhóm `large`, `cold`, `payload`). Số liệu
đầy đủ ở mục "Large, cold and 1 MiB bodies; large files read inline" trong
`doc/BENCHMARKS.md`; dữ liệu thô ở
`benchmarks/results/linux_io_ab_20261214.jsonl`.

**File lớn: đã sửa.** FACT: trên `dev`, file trên 64 KiB được stream qua
`tokio::fs::File`. Với mỗi 128 KiB, việc đó tốn một lần chuyển sang blocking
pool, một lần `memset` 128 KiB và một lần copy thêm từ buffer nội bộ của Tokio.
Hậu quả là file 65 KiB tốn CPU gấp 2,9 lần file 64 KiB. Bản sửa: khi
`static_io` đã chọn inline, thân file lớn cũng được đọc trên thread của kết
nối, mỗi lần tối đa 128 KiB, thẳng vào buffer chưa khởi tạo.

| Ô đo | Trước | Sau | CPU/request |
|---|---:|---:|---|
| static 65 KiB C32 | 38.149 RPS | 88.910 RPS | 72 → 24 µs |
| static 1 MiB C1 | 1.667 RPS | 2.477 RPS | 594 → 380 µs |
| static 1 MiB C32 | 4.757 RPS | 8.998 RPS | 581 → 264 µs |

Bộ nhớ vẫn được giới hạn bởi write buffer của HTTP/1, không phải bởi kích
thước file. FACT: 64 kết nối cùng tải file 256 MiB mà không đọc giữ RSS ở 16
MiB khi chạy inline, 28 MiB khi chạy qua blocking pool. Chế độ `blocking_pool`
và mặc định trên Windows không đổi.

**File chưa có trong cache: chưa thấy rủi ro trên đĩa này.** FACT: với 65.536
file 16 KiB, mỗi file được loại khỏi page cache bằng `posix_fadvise` trước mỗi
lần chạy. Inline đạt 56k RPS, blocking pool 48k. Khi có thêm một client đọc
file đã cache chạy song song, client đó có p99 0,53 ms với inline và 0,80 ms
với blocking pool. GIỚI HẠN: ở máy ảo này, một lần đọc cold chỉ là một request
virtio được cache của host trả lời trong vài chục µs. Ổ quay hoặc volume bị
throttle chưa được đo, và đó chính là trường hợp `blocking_pool` được tạo ra để
xử lý.

**Payload PHP 1 MiB: đã đo, chưa sửa.** FACT: phía Hamster tốn khoảng 590–600
µs CPU cho mỗi chiều 1 MiB. `strace` cho thấy body request đi sang worker
trong khoảng 19 lần `write` (mỗi lần khoảng 55 KiB), mỗi lần phải chờ PHP đọc
cạn một pipe 64 KiB. INFERENCE: chiều request bị giới hạn bởi dung lượng pipe
và số lần đánh thức process mà nó gây ra.

## 5. Dư địa tối ưu, hiệu chỉnh theo số liệu

| Thành phần | Bản đề xuất | Sau khi đối chiếu |
|---|---|---|
| Rust HTTP core | Thấp | Thấp |
| Static I/O Linux, file nhỏ | Trung bình | Thấp: khoảng 60% mức trần `not_found`, đã nhanh hơn FrankenPHP 1,9× |
| Static I/O Linux, file lớn | — | Đã thu hẹp từ 1,5 đến 2,3× (mục 4); phần còn lại là copy của kernel |
| Static I/O Windows | Cao | Cao, cần ETW trước khi sửa |
| PHP protocol encode/decode | Thấp đến trung bình | Thấp (đã tối ưu 13/12) |
| PHP IPC, payload nhỏ | Trung bình đến cao | Thấp: mỗi request đã chỉ còn ba system call phía worker |
| PHP IPC, payload lớn | (gộp chung) | Cao: pipe 64 KiB, khoảng 19 lần đánh thức cho mỗi MiB |
| Laravel | Ngoài phạm vi | Ngoài phạm vi |

## 6. Kế hoạch

Trong 0.9.x, theo thứ tự:

1. **Static trên Windows.**
   - **Đã đo A/B `static_io = "inline"` so với mặc định `blocking_pool` (15/12/2026)** bằng `benchmarks/static_http.ps1` (22 B, 64 KiB, 65 KiB, 1 MiB) và quét bão hòa `benchmarks/windows_saturation.ps1` trên Windows 11 Pro (i5-12400 6C/12T, Defender bật; số liệu ở `doc/BENCHMARKS.md`, dữ liệu thô ở `benchmarks/results/windows_static_io_ab_20261215.jsonl` và `windows_saturation_20261215.jsonl`):
     - FACT: `inline` giảm CPU 22–30% và tăng RPS ở C1 (+26,9% ở 22 B, +36,9% ở 64 KiB, +36,4% ở 65 KiB) cũng như 1 MiB C32 (+23,0%, RSS đỉnh giảm 20,5 → 14,0 MiB).
     - FACT: ở file nhỏ, cả `blocking_pool` và `inline` đều chạm trần tại ~15–16k RPS ở C8 (`16.208` vs `16.022` RPS) — xác nhận nút thắt nằm ở đường mở file/NTFS/minifilter của Windows, không phải bước chuyển sang Tokio blocking pool.
     - FACT: `inline` bị tụt mạnh ở `1 MiB C1` (`1.172 → 756` RPS, p99 vọt từ `1,38 → 15,27` ms) và có p99 sau bão hòa tệ hơn ở C64–C256 (`36,87` vs `26,52` ms ở C256), củng cố việc giữ `blocking_pool` làm mặc định trên Windows.
   - **Đã chạy capture ETW C4/C8 (15/12/2026)** theo `doc/WINDOWS_STATIC_PROFILING.md` (`wpr -start GeneralProfile -start FileIO -start Minifilter`, phân tích bằng `xperf` + `ntkrnlmp.pdb`; số liệu đầy đủ ở `doc/BENCHMARKS.md`, "Windows static ETW profile"):
     - FACT: **0 disk I/O vật lý** trên `index.html`; mỗi request 22 B phát sinh **8 `FileIo` IRP** (`1 Create`, `2 FileNameInformation` + `1 FileNormalizedNameInformation` bên trong một lần gọi `GetFinalPathNameByHandleW`, `1 FileAllInformation` từ `file.metadata()`, `1 Read`, `1 Cleanup`, `1 Close`) và **24 minifilter callback** qua 5 minifilter trên ổ `D:` (`UCPD`, `WdFilter`, `bfs`, `Wof`, `FileInfo`).
     - FACT: `MsMpEng.exe` (Microsoft Defender) tiêu tốn **9,7% (C4) và 8,2% (C8)** CPU không rảnh toàn hệ thống dù file nằm gọn trong cache.
     - FACT: từ C4 lên C8, các luồng blocking bị **lock convoy** trên khóa kernel `Executive` (số lần chờ ×3,0, thời gian chờ trung bình `21,4 → 119,4 µs`) và `WrResource` (số lần chờ ×5,8, trung bình `20,6 → 119,3 µs`); số lượt `hw-blocking → hw-blocking` đánh thức nhau tăng ×3,6 (`20.560 → 73.319` trong 2 s), làm thời gian từng `FileIo` IRP tăng 1,5–4,8×, trong khi handoff Tokio (`hw-async → hw-blocking`) giữ nguyên ở ~1,14 lần/request.
     - Kết luận: nút thắt trần ~16k RPS là tranh chấp khóa NTFS/Filter Manager trên cùng FCB và chi phí 8 IRP/24 callback mỗi request; tối ưu tiếp (giảm `QueryInfo` IRP hoặc cache handle giữ containment) giữ ở nhóm R&D sau 1.0.
2. **Pipe của PHP worker trên Linux: đã làm (14/12).**
   - Stdin của worker giờ được nâng lên 256 KiB, bằng stdout.
   - FACT: POST 1 MiB tăng từ 2.109 lên 2.544 RPS (+21%), CPU phía Hamster giảm 17%. Số `write` trên 500 request giảm từ 9.485 xuống 2.972.
   - Pipe 1 MiB chỉ thêm khoảng 5% nhưng với 64 worker sẽ vượt giới hạn mềm `pipe-user-pages-soft`, nên giữ 256 KiB.
   - Còn lại: client gửi body 1 MiB tới server trong khoảng 17 lần `recvfrom`; đường prefork (Unix socket) chưa đo.
3. **Cold read trên ổ chậm.** Đo lại nhóm `cold` trên một volume bị throttle (cgroup `io.max` hoặc `dm-delay`). Đây là bước kiểm chứng chính sách `auto`, chưa phải sửa gì.

Sau 1.0 (R&D, không hứa phiên bản):

- io_uring;
- shared memory cho IPC;
- sendfile/TransmitFile: chỉ có tác dụng khi không có TLS, và hyper đang giữ socket;
- mmap;
- cache file handle (phải giữ nguyên tính chất containment).

## 7. Chưa xác minh

- Ổ chậm thật.
- File lớn qua HTTP/2 và qua TLS.
- Đường prefork với payload lớn.
