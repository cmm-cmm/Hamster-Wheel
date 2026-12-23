title: Xử lý sự cố
nav: Xử lý sự cố
description: Tìm thông báo hoặc mã trạng thái bạn đang gặp và cách xử lý.
---
## Làm trước tiên {#first}

1. Chạy `--validate`. Đa số vấn đề lộ ra ở đây, kèm vị trí trong file.
2. Đọc thông báo của máy chủ: ở cửa sổ đang chạy nó, `journalctl -u hamster-wheel -n 50` trên Linux, hoặc `docker logs hamster-wheel`.
3. Hỏi thẳng máy chủ, không qua bộ nhớ đệm của trình duyệt: `curl -i http://127.0.0.1:8080/`.

Nội dung trả lời khi có lỗi là một đoạn chữ ngắn, như `PHP Worker Queue Full`. Tìm đoạn chữ đó bên dưới.

## Máy chủ không khởi động {#start}

| Thông báo | Cách xử lý |
| --- | --- |
| `cannot listen on ...: Address already in use` | Chương trình khác đang giữ cổng, thường là IIS, Apache, nginx hoặc một bản chạy trước đó. Tìm bằng `sudo ss -ltnp` trên Linux hoặc `netstat -ano` trên Windows, hoặc dùng cổng khác |
| `cannot listen on ...: Permission denied` | Cổng dưới 1024 cần thêm quyền trên Linux. Dùng service systemd, hoặc cổng như 8080 |
| `root ... cannot be canonicalized` | Thư mục không tồn tại, hoặc user chạy máy chủ không mở được |
| `unknown field` | Thiết lập viết sai tên hoặc đặt sai phần. So với [file tham chiếu](gh:doc/hamster.reference.toml) |
| `is not a valid hostname` | Tên host không được chứa `*`, số cổng hoặc `http://` |
| Chạy tay được nhưng chạy service Linux thì không | Website nằm trong `/home`, hoặc user `hamster-wheel` không đọc được. Xem [phân quyền](docs:linux#permissions) |
| Ứng dụng PHP không sẵn sàng | Xem [bên dưới](#php) |

## Không vào được trang {#unreachable}

- **Từ máy khác:** `listen` phải là `0.0.0.0:...`, không phải `127.0.0.1:...`, và tường lửa phải cho phép cổng đó.
- **Trong Docker:** như trên, và phải mở cổng bằng `-p`.
- **HTTPS chuyển hướng tới cổng lạ:** dùng cùng số cổng bên trong và bên ngoài container. Xem [Docker](docs:docker#https).

## 404 Not Found {#404}

- **Ở mọi trang, kèm chữ `Unknown Host`:** tên trên thanh địa chỉ không phải `name` hoặc alias của host nào. Thêm tên đó, hoặc địa chỉ IP, vào `aliases`, hoặc ghi `default = true` ở host sẽ trả lời mọi tên.
- **Chỉ CSS, JavaScript hoặc ảnh:** có lẽ `root` lặp lại phần `path` của location. Xem [URL thành file như thế nào](docs:static-files#mapping). Với Laravel, mỗi thư mục công khai còn cần [location riêng](docs:laravel-symfony#laravel).
- **Chỉ một số địa chỉ của ứng dụng một trang:** xem [ứng dụng một trang](docs:static-files#spa).
- **Một file:** tên file bắt đầu bằng dấu chấm, hoặc `deny_paths` hay `deny_names` đang chặn nó.

## Các mã trạng thái khác {#status}

| Mã và nội dung | Ý nghĩa và cách xử lý |
| --- | --- |
| `400 Bad Request` | Request sai định dạng, hoặc không có tên host hợp lệ |
| `403 Forbidden` | Đường dẫn dẫn ra ngoài `root`, thường do liên kết tượng trưng, hoặc file không đọc được |
| `405 Method Not Allowed` | Form được gửi tới location `static`, nơi chỉ phục vụ file |
| `411 Length Required` | Client gửi dữ liệu tới `fastcgi` mà không khai báo độ dài |
| `413 Payload Too Large` | Request lớn hơn `max_request_body` của PHP worker. Xem [tải lên](docs:laravel-symfony#uploads) |
| `421 Misdirected Request` | Tên không có trong `names` của chứng chỉ. Xem [HTTPS](docs:https) |
| `500` từ ứng dụng của bạn | Xem log của chính ứng dụng |
| `502 PHP Worker Error` hoặc `PHP Worker Unavailable` | PHP bị crash, thoát giữa chừng, hoặc cần nhiều hơn [`memory_limit`](docs:laravel-symfony#workers). Log máy chủ có thông báo của PHP |
| `502 FastCGI Unavailable` | PHP-FPM chưa chạy, hoặc không mở được socket. Xem [PHP-FPM](docs:php-fpm#linux) |
| `502 Bad Gateway` | Dịch vụ phía sau `proxy` chưa chạy hoặc đã đóng kết nối |
| `503 PHP Worker Queue Full` | Nhiều request hơn sức của worker. Tìm trang chậm, rồi tăng [worker](docs:laravel-symfony#workers) |
| `503 FastCGI Busy` | Mọi chỗ của PHP-FPM đều bận. Tăng `concurrency` cùng với `pm.max_children` |
| `503 Request Body Memory Budget` | Quá nhiều dữ liệu tải lên cùng lúc. Tăng `max_body_memory` nếu còn bộ nhớ |
| `504 PHP Worker Execution Timeout` | Trang chạy lâu hơn `request_timeout`. Mặc định chỉ 5 giây |
| `504 Upstream Response Timeout` | Dịch vụ không trả lời kịp. Tăng `response_header_timeout` |

## PHP worker không khởi động {#php}

- **Thử chính PHP:** chạy `executable` trong cấu hình của bạn kèm `-v`.
- **Khởi động quá lâu:** tăng `startup_timeout` lên 30 hoặc 60. Lần đầu sau khi triển khai là chậm nhất, nhất là trên Windows có phần mềm diệt virus.
- **Laravel:** phải cài `laravel/octane` phiên bản 2, và `HAMSTER_LARAVEL_PATH` phải là thư mục chứa file `artisan`.
- **Symfony:** chạy `cache:warmup` với cùng `APP_ENV`, bằng user tạo ra file mà máy chủ đọc được.
- **`prefork`:** cần Linux và extension `pcntl` của PHP. Hãy thử tắt nó.
- **Log có `out of memory`:** container hoặc máy có quá ít bộ nhớ cho chừng đó worker. Giảm số worker, hoặc cấp thêm bộ nhớ. Xem [Docker](docs:docker#workers).
- **Sau khi nâng cấp:** chương trình và thư mục `php-worker` phải cùng phiên bản.

## PHP chậm, hoặc mỗi lần chỉ tải được một trang {#slow}

Có lẽ máy chủ chỉ chạy một worker, là mức mặc định. Tìm `worker pool` trong log máy chủ: dòng đó ghi số worker, bộ nhớ cho mỗi worker và nơi chúng được đặt. Sau đó đặt lại [worker và bộ nhớ](docs:laravel-symfony#workers).

## Đã sửa mà không thấy thay đổi {#no-effect}

- **Code PHP:** worker còn giữ code cũ. [Hãy thay chúng](docs:laravel-symfony#deploy).
- **Cấu hình:** cần reload, và một số thiết lập cần [khởi động lại](docs:operations#reload). Tìm dòng `Configuration reload refused` trong log.
- **CSS hoặc JavaScript:** trình duyệt có thể giữ bản cũ. Tải lại bằng `Ctrl+Shift+R`.

## Vẫn chưa được? {#help}

[Tạo một issue](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=bug_report.yml) kèm:

- kết quả của `hamster-wheel --version` và hệ điều hành của bạn;
- kết quả của `--validate`;
- phần liên quan trong `hamster.toml`, **đã xóa mật khẩu, khóa và token**;
- bạn đã làm gì, mong đợi gì và thực tế ra sao, cùng các dòng log lúc đó.
