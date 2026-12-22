title: PHP-FPM và PHP truyền thống
nav: PHP truyền thống (PHP-FPM)
description: Chạy WordPress, wiki và các ứng dụng PHP truyền thống qua FastCGI mà không phải sửa chúng.
---
Dùng handler `fastcgi` cho ứng dụng viết để chạy trên Apache, hoặc nginx với PHP-FPM. PHP chạy đúng như chúng mong đợi, có đủ `$_POST`, `header()`, session và tải file lên. Bạn tự khởi động PHP, còn Hamster Wheel chuyển request tới đó.

DokuWiki và FlatPress nằm trong bộ kiểm thử của dự án. WordPress dùng PHP theo cùng cách nhưng dự án chưa kiểm thử.

## Linux với PHP-FPM {#linux}

@@code

Lệnh thứ hai cho biết tên socket, ví dụ `php8.3-fpm.sock`. Dùng nó ở đây:

@@code

Cho máy chủ quyền dùng socket bằng cách thêm nó vào nhóm sở hữu socket, rồi khởi động lại:

@@code

Đặt `concurrency` bằng `pm.max_children` trong file pool của PHP-FPM; trên Debian hoặc Ubuntu mới cài, số này là 5. Mặc định ở đây là 1, tức mỗi lần chỉ xử lý một request.

## Windows với php-cgi {#windows}

`php-cgi.exe` trả lời từng request một, nên hãy khởi động vài tiến trình, mỗi tiến trình một cổng:

@@code

@@code

Hamster Wheel không khởi động các tiến trình này, cũng không chạy lại khi chúng dừng. Với website thật, hãy chạy chúng như service.

## File nào được chạy {#routing}

1. Đường dẫn chỉ tới một file `.php` thì file đó được chạy.
2. File khác có tồn tại, như ảnh, được gửi nguyên trạng.
3. Thư mục thì chạy `index.php` bên trong, hoặc gửi `index.html`.
4. Mọi thứ còn lại chạy `index.php` chính, nên địa chỉ "đẹp" hoạt động mà không cần thêm luật.

## Chuyển từ Apache: .htaccess {#htaccess}

File `.htaccess` không được đọc. Đa số ứng dụng dùng nó cho hai việc:

- **Địa chỉ đẹp.** Quy tắc 4 ở trên đã lo.
- **Giấu thư mục riêng tư.** Bạn phải tự khai báo, nếu không file bên trong có thể bị tải về.

@@code

Đây là danh sách cho DokuWiki. Với ứng dụng khác, hãy tìm các file `.htaccess` có dòng `Deny from all` hoặc `Require all denied` rồi liệt kê thư mục chứa chúng. Sau đó thử mở một file trong đó bằng trình duyệt: phải nhận `404`.

Thư mục chứa file khách tải lên không bao giờ được chạy PHP. Location `static` không chạy cũng không gửi file `.php`, nên hãy khai báo thư mục đó là `static`. Với WordPress:

@@code

## Tải lên và trang chậm {#limits}

- Kích thước tải lên do PHP giới hạn: tăng `upload_max_filesize` và `post_max_size` trong `php.ini`.
- `response_timeout` trong `[hosts.locations.fastcgi]` là thời gian PHP được phép im lặng. Mặc định là 60 giây.
- Nếu PHP ở máy khác, dùng địa chỉ dạng số như `10.0.0.5:9000`. Tên máy không được chấp nhận. Cả hai máy phải có ứng dụng ở cùng đường dẫn.
