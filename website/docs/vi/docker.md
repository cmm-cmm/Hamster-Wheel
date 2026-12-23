title: Chạy bằng Docker
nav: Docker
description: Dùng image chính thức cho website tĩnh và proxy, ghép với PHP-FPM bằng Docker Compose, hoặc build một image cho ứng dụng Laravel rồi chọn số worker và bộ nhớ.
---
Image là `cmmcmm/hamster-wheel` trên [Docker Hub](https://hub.docker.com/r/cmmcmm/hamster-wheel), có bản sao ở `ghcr.io/cmm-cmm/hamster-wheel`. Image dành cho `linux/amd64` và chạy bằng user thường (uid 10001), không phải root.

## Chạy lần đầu {#run}

@@code

Luôn thêm `--init`, hoặc `init: true` trong Compose, để tín hiệu dừng và reload tới được máy chủ và các tiến trình đã kết thúc được dọn dẹp.

## Website của bạn {#site}

@@code

@@code

Có hai điểm khác so với khi không dùng Docker:

- Lắng nghe trên `0.0.0.0`. Nếu dùng `127.0.0.1`, chỉ bên trong container mới truy cập được.
- Các file bạn mount phải cho uid 10001 đọc.

## HTTPS {#https}

Dùng **cùng một số cổng bên trong và bên ngoài** container. Lệnh chuyển hướng sang HTTPS và thông báo HTTP/3 ghi đúng cổng máy chủ đang lắng nghe, nên `443:8443` sẽ đưa trình duyệt tới cổng 8443 không được mở.

@@code

Sau đó đặt `listen = "0.0.0.0:80"` và thêm phần `[server.tls]` trong trang [HTTPS](docs:https). Docker Engine 20.10 trở lên cho phép user thường lắng nghe cổng 80 và 443 bên trong container. Dòng `udp` chỉ cần cho HTTP/3.

## PHP truyền thống với PHP-FPM {#php-fpm}

Với WordPress và các ứng dụng truyền thống, hãy chạy PHP-FPM trong container thứ hai:

@@code

@@code

- `servers` nhận địa chỉ dạng số, không nhận tên service như `php-fpm`. Vì vậy container PHP có địa chỉ cố định.
- Cả hai container phải thấy ứng dụng ở cùng một đường dẫn, ở đây là `/var/www/html`.
- `concurrency` là số request PHP-FPM xử lý cùng lúc. Image PHP chính thức cho phép 5, trừ khi bạn đổi `pm.max_children`.

## Laravel trong một image {#laravel}

Image Hamster Wheel không có PHP, nên hãy chép máy chủ vào image PHP chính thức. Ứng dụng cần có [Laravel Octane](docs:laravel-symfony#laravel).

@@code
@@ # PHP leaves OPcache and JIT off for workers unless told otherwise => # PHP tắt OPcache và JIT với worker nếu bạn không đặt gì

Dùng `hamster.toml` ở trang [Laravel và Symfony](docs:laravel-symfony#laravel), với `executable = "/usr/local/bin/php"`. Chép chương trình và thư mục `php-worker` từ cùng một phiên bản image.

Build bằng `docker build --pull -t my-app .` để có bản PHP mới nhất: JIT cần PHP 8.5.14 trở lên. Mục [OPcache và JIT](docs:php-workers#opcache) giải thích hai thiết lập này.

## Worker và bộ nhớ {#workers}

Mỗi worker xử lý một request tại một thời điểm, còn `memory_limit` là lượng bộ nhớ một request được dùng trước khi PHP dừng nó. Nếu không đặt gì, bạn có **1 worker với 128 MB**: số 1 là mặc định của máy chủ, còn 128 MB là mặc định của PHP, vì image PHP chính thức không có `php.ini`. Mức đó đủ để chạy thử, nhưng quá ít cho khách thật.

Đặt cả hai khi chạy container:

@@code

Hoặc trong Compose:

@@code

Xem thêm trang [PHP worker và bộ nhớ](docs:php-workers): chọn giá trị theo cỡ container, kiểm tra giá trị đang chạy, và `502`, `503` nghĩa là gì. Trang đó cũng có cách đặt cho bản 1.0.1, vốn chưa nhận hai biến này.

## Code mới {#deploy}

Worker giữ nguyên code đã nạp.

- **Code nằm trong image:** build lại image và chạy container mới.
- **Code mount từ máy chủ ngoài:** thay các worker. Không request nào bị rớt, và nếu code mới không khởi động được, worker cũ vẫn chạy tiếp và log cho biết lý do.

@@code

> **Đừng dùng với bản 1.0.1 trở về trước:** ở các bản đó, tín hiệu này làm máy chủ dừng hẳn. Hãy khởi động lại container.

## Log, reload và dừng {#operate}

@@code
@@ # Check the edited configuration, then apply it => # Kiểm tra cấu hình đã sửa, rồi áp dụng
@@ # Load new PHP code that is mounted from the host => # Nạp code PHP mới được mount từ máy chủ ngoài
@@ # Load renewed certificates => # Nạp chứng chỉ đã gia hạn
@@ # Let requests finish, then stop => # Đợi các request hoàn tất rồi dừng

> **Nếu reload không nhận thay đổi của bạn:** một số trình soạn thảo lưu bằng cách thay hẳn file, còn container vẫn giữ bản cũ của file được mount riêng lẻ. Hãy khởi động lại container, hoặc mount cả thư mục chứa `hamster.toml` thay vì chỉ một file.
