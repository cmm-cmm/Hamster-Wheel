title: Cài đặt trên Windows
nav: Windows
description: Chạy Hamster Wheel trên Windows 10, Windows 11 hoặc Windows Server 2019 trở lên, thêm PHP và cho khởi động cùng máy.
---
## Tải về và giải nén {#install}

Bạn cần Windows 64-bit. Không có trình cài đặt, cũng không phải cài thêm Visual C++ runtime.

@@code
@@ # Should print True => # Phải in ra True

Phần còn lại của trang này giả định bạn đặt ở `C:\hamster`. Bên trong có:

| Mục | Là gì |
| --- | --- |
| `hamster-wheel.exe` | Máy chủ |
| `hamster.toml` | Cấu hình mẫu |
| `public\` | Trang chào mừng |
| `php-worker\` | Các script chạy ứng dụng Laravel, Symfony và PSR-15 |
| `winsw\` | Các file để chạy như một Windows service |

## Chạy thử {#run}

@@code

Mở <http://localhost:8080>. Nhấn `Ctrl+C` để dừng: các request đang xử lý sẽ được hoàn tất trước.

Trong `hamster.toml`, hãy viết đường dẫn Windows bằng dấu gạch chéo xuôi: `root = "C:/sites/shop/public"`. Dấu `\` đơn có ý nghĩa đặc biệt trong định dạng này.

## Thêm PHP {#php}

Chỉ cần khi bạn chạy ứng dụng PHP.

1. Tải **PHP 8.5, x64, Non Thread Safe** từ [windows.php.net](https://windows.php.net/download/), bản 8.5.12 trở lên. Đừng dùng bản Thread Safe.
2. Giải nén, ví dụ vào `C:\php\8.5`.
3. Sao chép `php.ini-production` thành `php.ini` và bật các extension ứng dụng cần. Nên thêm cả `opcache.enable_cli=1`, nếu không worker sẽ chạy [không có OPcache](docs:php-workers#opcache).
4. Kiểm tra: `C:\php\8.5\php.exe -v` phải in ra phiên bản và chữ `NTS`.

Sau đó làm theo [Laravel và Symfony](docs:laravel-symfony), hoặc [PHP truyền thống](docs:php-fpm#windows) nếu là WordPress và các ứng dụng tương tự.

## Điều khiển máy chủ đang chạy {#control}

Đặt tên điều khiển cho máy chủ là bạn có thể quản lý nó từ cửa sổ khác:

@@code

@@code

Chạy các lệnh này bằng đúng tài khoản Windows đang chạy máy chủ. Tài khoản khác, kể cả administrator, sẽ nhận `Access is denied`. Trang [vận hành](docs:operations) cho biết reload thay đổi được những gì. `reload-workers` nạp [code PHP mới](docs:laravel-symfony#deploy).

## Khởi động cùng Windows {#service}

Thư mục `winsw` có mẫu để chạy Hamster Wheel như một Windows service bằng [WinSW](https://github.com/winsw/winsw) 2.11.0. Mẫu này lo việc dừng đúng cách để request PHP không bị cắt ngang.

Cách này cần build một thành phần phụ nhỏ ngay trên máy bạn, một tài khoản ít quyền và vài phân quyền. Làm theo [hướng dẫn vận hành Windows](gh:doc/WINDOWS_OPERATIONS.md) (tiếng Anh), mục "WinSW deployment". Giữ `[server.control]` trong cấu hình vì service dùng nó để dừng máy chủ.

## Bảo vệ file và cổng {#security}

- Chỉ mở cổng 80 và 443 trong Windows Firewall. Đừng mở cổng quản trị 9090 ra mạng.
- Chỉ cho tài khoản chạy service và administrator đọc `hamster.toml` và private key:

@@code

Thay `NT AUTHORITY\LocalService` bằng tài khoản chạy máy chủ của bạn.

## Nâng cấp {#upgrade}

1. Giải nén bản mới vào thư mục khác, ví dụ `C:\hamster-new`.
2. Kiểm tra cấu hình của bạn bằng chương trình mới: `C:\hamster-new\hamster-wheel.exe --config C:\hamster\hamster.toml --validate`.
3. Dừng máy chủ.
4. Giữ lại bản sao của `hamster-wheel.exe` và `php-worker` cũ, rồi thay cả hai bằng bản mới. Hai thứ này phải cùng phiên bản.
5. Khởi động lại máy chủ.

Muốn quay về bản cũ, hãy dừng máy chủ và khôi phục hai bản sao đó.
