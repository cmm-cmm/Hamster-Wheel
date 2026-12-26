title: Laravel, Symfony và PSR-15
nav: Laravel và Symfony
description: Giữ ứng dụng PHP luôn được nạp sẵn giữa các request, để mỗi request không phải khởi động lại từ đầu.
---
## Cách hoạt động {#how}

PHP truyền thống nạp lại toàn bộ framework cho mỗi request. Với `php_worker`, Hamster Wheel khởi động vài tiến trình PHP, gọi là worker. Mỗi worker nạp ứng dụng một lần rồi trả lời hết request này đến request khác.

Vì ứng dụng luôn nằm trong bộ nhớ, code không được giữ dữ liệu của một khách trong biến static hoặc singleton. Với ứng dụng gọi thẳng `header()` hoặc đọc `$_POST`, như WordPress, hãy dùng [PHP-FPM](docs:php-fpm).

## Laravel {#laravel}

Cài [Laravel Octane](https://laravel.com/docs/octane) 2 vào ứng dụng. Hamster Wheel dùng code của Octane để tách biệt các request; bạn không cần chọn hay khởi động máy chủ Octane nào.

@@code

@@code
@@ # Built CSS and JavaScript, served without PHP => # CSS và JavaScript đã build, gửi thẳng không qua PHP
@@ # Everything else goes to Laravel => # Mọi thứ còn lại đi vào Laravel
@@ # any other name or IP too => # nhận cả tên khác và địa chỉ IP

> **Với bản 1.0.1 trở về trước,** ghi `workers = 4` và bỏ `memory_limit` cùng `default`, vì bản đó chưa nhận. Xem [PHP worker và bộ nhớ](docs:php-workers#older).

Trên Windows, dùng `executable = "C:/php/8.5/php.exe"`, `script = "C:/hamster/php-worker/laravel_worker.php"` và đường dẫn ứng dụng của bạn.

**Tên miền của bạn.** `default = true` cho host này trả lời dù website được mở bằng địa chỉ nào. Khi `name` và `aliases` đã có tên miền thật, hãy bỏ dòng này, để không ai khiến ứng dụng tạo liên kết với tên do họ tự chọn.

**File trong `public`.** Request dưới `/` đi vào Laravel, và Laravel không gửi file. Hãy cho mỗi thư mục hoặc file công khai một location `static` riêng, như `/build` ở trên. Lưu ý `root` là `public`, không phải `public/build`.

**File người dùng tải lên.** `php artisan storage:link` tạo liên kết dẫn ra ngoài `public`, và máy chủ từ chối đi theo. Hãy lưu file công khai vào thư mục thật: trong `config/filesystems.php`, đặt `root` của disk `public` là `public_path('storage')`, rồi thêm location `static` cho `/storage`.

**Quyền ghi.** User chạy máy chủ phải ghi được vào `storage` và `bootstrap/cache`. Trên Linux, xem [phân quyền](docs:linux#permissions).

## Symfony {#symfony}

Chuẩn bị ứng dụng cho production trước. Cache phải sẵn sàng trước khi worker khởi động.

@@code

@@code

Nếu lớp kernel không phải `App\Kernel`, ghi tên nó vào `HAMSTER_SYMFONY_KERNEL`.

## Slim và ứng dụng PSR-15 khác {#psr15}

Dùng `psr15_worker.php` và đặt `HAMSTER_PSR15_ENTRY` là một file PHP nhỏ, dựng ứng dụng rồi trả về mà không chạy nó:

@@code

## Bao nhiêu worker, bao nhiêu bộ nhớ {#workers}

Mỗi worker xử lý một request tại một thời điểm. **Nếu không ghi `workers`, bạn có 1 worker.** Nếu không ghi `memory_limit`, PHP dùng thiết lập của chính nó: giá trị trong `php.ini`, hoặc 128 MB.

`workers = "auto"` cho hai worker mỗi nhân CPU, trong phạm vi ba phần tư bộ nhớ. Nó theo giới hạn của container. Sau đó điều chỉnh:

- **Các trang chủ yếu chờ** cơ sở dữ liệu hoặc dịch vụ khác: dùng số lớn hơn.
- **Có trang cần nhiều bộ nhớ**, như xuất dữ liệu hoặc xử lý ảnh: tăng `memory_limit`, và giảm `workers` nếu không còn đủ chỗ cho cả hai.
- **Giữ số worker × `memory_limit` thấp hơn bộ nhớ bạn có.** Đây là mức trần, không phải phần giữ trước, nhưng khi hết bộ nhớ thì hệ thống sẽ dừng worker. Máy chủ cảnh báo điều này lúc khởi động.

Hai biến môi trường `HAMSTER_PHP_WORKERS` và `HAMSTER_PHP_MEMORY_LIMIT` thay cho hai thiết lập trên. Cách này tiện [khi dùng Docker](docs:docker#workers). Log máy chủ ghi giá trị đang dùng và nơi chúng được đặt.

Khi mọi worker đều bận, request xếp hàng chờ: `queue_capacity`, mặc định tám chỗ cho mỗi worker. Khi hàng đợi đầy, khách nhận `503`. Trang [PHP worker và bộ nhớ](docs:php-workers) có bảng chọn theo cỡ máy, cách kiểm tra giá trị đang chạy và cách đặt cho bản 1.0.1.

## Các thiết lập hữu ích {#settings}

Đặt trong `[hosts.locations.php]`:

| Thiết lập | Mặc định | Dùng để |
| --- | --- | --- |
| `workers` | 1 | Xử lý nhiều request cùng lúc hơn: một con số, hoặc `"auto"` |
| `memory_limit` | của PHP, thường là 128 MB | Đặt mức bộ nhớ một request được dùng, như `"256M"` |
| `opcache` | của PHP, thường là tắt | `"jit"` để bật [OPcache và JIT](docs:php-workers#opcache). Cần bản 1.2.0 trở lên |
| `request_timeout` | 5 giây | Dừng request chạy quá lâu. Khách nhận `504` |
| `slow_request_ms` | tắt | Ghi vào log máy chủ mỗi request trả lời chậm hơn số mili giây này, kèm thời gian đợi worker và thời gian PHP chạy. Cần bản 1.2.0 trở lên |
| `startup_timeout` | 5 giây | Cho phép lần khởi động đầu chậm. Với Laravel, dùng 30 trở lên |
| `max_requests` | không giới hạn | Thay worker sau số request này, để tránh rò rỉ bộ nhớ chậm |
| `max_worker_memory` | không giới hạn | Thay worker có tiến trình lớn hơn số byte này |
| `max_request_body` | 1 MiB | Nhận request lớn hơn, tối đa 6 MiB |
| `prefork` | tắt | Chỉ trên Linux: các worker dùng chung bộ nhớ. Cần extension `pcntl` |

Worker chỉ được thay giữa hai request. Nếu một worker bị crash, worker mới sẽ thay vào và các worker khác vẫn làm việc bình thường.

## Tải lên file lớn hơn 6 MB {#uploads}

Một request tới PHP worker tối đa 6 MiB. Với file lớn hơn, hãy tải thẳng lên kho lưu trữ như S3, hoặc dùng [PHP-FPM](docs:php-fpm) cho riêng đường dẫn đó vì nó không có giới hạn này.

## Cập nhật trực tiếp và file tải về lớn {#streaming}

Phản hồi dạng stream hoạt động như thường: `response()->stream()` và `response()->eventStream()` trong Laravel, `StreamedResponse` trong Symfony. Mỗi stream chiếm một worker cho tới khi kết thúc. Stream không gửi gì trong `request_timeout` giây sẽ bị cắt, vì vậy thỉnh thoảng hãy gửi một dòng comment.

Để gửi file lớn mà không chiếm worker, khai báo thư mục chứa chúng:

@@code

Rồi gọi `Symfony\Component\HttpFoundation\BinaryFileResponse::trustXSendfileTypeHeader()` một lần, ví dụ trong phương thức `boot` của một service provider. Sau đó `response()->download()` sẽ giao file cho máy chủ gửi.

## Sau khi triển khai code mới {#deploy}

Worker giữ nguyên code đã nạp, nên hãy thay chúng sau mỗi lần triển khai. Trên Linux:

@@code

Với Docker, khi code được mount từ máy chủ ngoài, dùng `docker kill -s USR2 hamster-wheel`. Trên Windows, khi đã đặt [`[server.control]`](docs:windows#control), dùng `.\hamster-wheel.exe --config hamster.toml --control reload-workers`.

Một worker sẽ khởi động với code mới trước. Khi nó sẵn sàng, các worker còn lại được thay lần lượt và không request nào bị rớt. Nếu code mới không khởi động được, worker cũ vẫn chạy tiếp và log máy chủ cho biết lý do. Trong chốc lát code cũ và mới chạy song song, nên migration cơ sở dữ liệu phải hợp với cả hai.

Reload cấu hình **không** nạp code PHP mới.

> **Đừng dùng với bản 1.0.1 trở về trước:** ở các bản đó, `SIGUSR2` làm máy chủ dừng hẳn và chưa có `reload-workers`. Hãy khởi động lại máy chủ.

## Xem lỗi PHP {#errors}

Log của framework hoạt động như thường. Những gì PHP ghi ra luồng lỗi sẽ xuất hiện trong [log máy chủ](docs:operations#logs). Đừng dùng `echo` để gỡ lỗi: với worker, nội dung đó không ra tới trang.
