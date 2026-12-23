title: Cài đặt trên Linux
nav: Linux
description: Cài gói trên Debian hoặc Ubuntu, dùng bản nén trên các bản Linux khác, và chạy Hamster Wheel như một service systemd.
---
Bạn cần hệ thống 64-bit (x86-64) có glibc 2.34 trở lên: Debian 12, Ubuntu 22.04 hoặc mới hơn. Alpine Linux dùng musl nên không được hỗ trợ.

## Debian và Ubuntu {#deb}

@@code

Gói cài đặt không tự khởi động máy chủ, để bạn sửa cấu hình trước. Khi đã sẵn sàng:

@@code

| Đường dẫn | Là gì |
| --- | --- |
| `/etc/hamster-wheel/hamster.toml` | Cấu hình của bạn. Nâng cấp vẫn giữ các thay đổi |
| `/usr/share/hamster-wheel/public/` | Trang chào mừng |
| `/usr/share/hamster-wheel/php-worker/` | Các script chạy ứng dụng Laravel, Symfony và PSR-15 |
| `/var/log/hamster-wheel/` | Nơi đặt file log |

## Các bản Linux khác {#tarball}

@@code

Chạy được từ thư mục bất kỳ, không cần root. Để cài thành service, đứng trong thư mục đó và chạy:

@@code

Sửa `/etc/hamster-wheel/hamster.toml` trước khi khởi động service: đặt `root` là `/usr/share/hamster-wheel/public` hoặc website của bạn.

## Các lệnh hằng ngày {#commands}

| Để | Chạy |
| --- | --- |
| Khởi động, dừng, khởi động lại | `sudo systemctl start hamster-wheel` (hoặc `stop`, `restart`) |
| Áp dụng cấu hình đã sửa | `sudo systemctl reload hamster-wheel` |
| Nạp code PHP mới | `sudo systemctl kill -s USR2 --kill-whom=main hamster-wheel` |
| Nạp chứng chỉ đã gia hạn | `sudo systemctl kill -s HUP --kill-whom=main hamster-wheel` |
| Xem thông báo | `journalctl -u hamster-wheel -f` |

Reload không làm ngắt kết nối. Nếu cấu hình mới có lỗi, cấu hình cũ vẫn được dùng. Trang [vận hành](docs:operations#reload) liệt kê những thay đổi cần khởi động lại.

## Cho service quyền truy cập website {#permissions}

Service chạy bằng user `hamster-wheel` và gần như chỉ được đọc hệ thống. Nhờ vậy, thiệt hại được hạn chế nếu ứng dụng bị xâm nhập. Điều này ảnh hưởng tới bạn ở ba điểm.

**File của bạn phải cho `hamster-wheel` đọc.** Hãy đặt website trong `/var/www` hoặc `/srv`. Service hoàn toàn không thấy `/home`.

**Thư mục mà ứng dụng ghi vào phải được cho phép.** Ứng dụng Laravel chạy bằng worker cần ghi vào `storage` và `bootstrap/cache`. Cho user quyền ghi:

@@code

Trong trình soạn thảo vừa mở, thêm các dòng sau, lưu lại rồi khởi động lại service:

@@code

**File log** đặt trong `/var/log/hamster-wheel`, nơi đã có sẵn quyền ghi.

## Nâng cấp hoặc gỡ bỏ {#upgrade}

Để nâng cấp, tải gói `.deb` mới và cài bằng `dpkg -i` như trên. Cấu hình được giữ nguyên, và service được khởi động lại nếu đang chạy. Nếu bản mới không đọc được cấu hình, service sẽ không khởi động và `journalctl -u hamster-wheel` cho biết lý do.

@@code
@@ # keeps the configuration and logs => # giữ lại cấu hình và log
@@ # removes them too => # xóa cả cấu hình và log
