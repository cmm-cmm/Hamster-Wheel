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

Trên Windows, dùng `executable = "C:/php/8.5/php.exe"`, `script = "C:/hamster/php-worker/laravel_worker.php"` và đường dẫn ứng dụng của bạn.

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

## Bao nhiêu worker là đủ {#workers}

Mỗi worker xử lý một request tại một thời điểm. Hãy bắt đầu với một worker cho mỗi nhân CPU. Nếu ứng dụng chủ yếu chờ cơ sở dữ liệu hoặc dịch vụ khác, thử tăng lên. Mỗi worker giữ một bản ứng dụng riêng trong bộ nhớ, với Laravel thường từ 100 MB trở lên.

Khi tất cả đều bận, request xếp hàng chờ: `queue_capacity`, mặc định tám chỗ cho mỗi worker. Khi hàng đợi đầy, khách nhận `503`.

## Các thiết lập hữu ích {#settings}

Đặt trong `[hosts.locations.php]`:

| Thiết lập | Mặc định | Dùng để |
| --- | --- | --- |
| `request_timeout` | 5 giây | Dừng request chạy quá lâu. Khách nhận `504` |
| `startup_timeout` | 5 giây | Cho phép lần khởi động đầu chậm. Với Laravel, dùng 30 trở lên |
| `max_requests` | không giới hạn | Thay worker sau số request này, để tránh rò rỉ bộ nhớ chậm |
| `max_worker_memory` | không giới hạn | Thay worker dùng nhiều hơn số byte này |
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

Worker giữ nguyên code đã nạp, nên hãy khởi động lại máy chủ sau mỗi lần triển khai:

@@code

Reload cấu hình không khởi động lại worker. Nếu chỉ có một máy chủ, khởi động lại sẽ gây gián đoạn ngắn trong lúc worker khởi động.

## Xem lỗi PHP {#errors}

Log của framework hoạt động như thường. Những gì PHP ghi ra luồng lỗi sẽ xuất hiện trong [log máy chủ](docs:operations#logs). Đừng dùng `echo` để gỡ lỗi: với worker, nội dung đó không ra tới trang.
