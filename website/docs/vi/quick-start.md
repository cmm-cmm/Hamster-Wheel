title: Bắt đầu nhanh
nav: Bắt đầu nhanh
description: Có một trang web hiện lên trong vài phút, rồi thay bằng website của bạn.
---
## 1. Khởi động máy chủ {#start}

Chọn một cách. Cách nào cũng cho ra trang chào mừng ở cổng 8080.

### Windows {#start-windows}

Trong PowerShell:

@@code

### Linux {#start-linux}

@@code

### Docker {#start-docker}

@@code

Mở <http://localhost:8080>. Muốn dừng máy chủ, nhấn `Ctrl+C`.

## 2. Phục vụ file của bạn {#your-files}

Tạo một thư mục có file `index.html`, ví dụ `my-site/public/index.html`. Bên cạnh `public`, tạo file `my-site/hamster.toml`:

@@code

Nghĩa là: lắng nghe ở cổng 8080 của máy này, trả lời các request tới `localhost`, và lấy mọi thứ từ thư mục `public`. Đường dẫn tương đối như `public` được tính từ nơi đặt file `hamster.toml`.

## 3. Kiểm tra file rồi chạy {#check}

@@code

Nếu chưa cài chương trình vào hệ thống, hãy ghi cả đường dẫn: `.\hamster-wheel.exe` trên Windows, `./bin/hamster-wheel` với bản nén cho Linux.

`--validate` chỉ đọc file, không khởi động gì. Khi mọi thứ ổn, dòng đầu tiên là:

@@code

Khi có lỗi, nó chỉ đúng chỗ sai. Ví dụ dưới đây là do thư mục `root` không tồn tại:

@@code

`hosts[0]` là host đầu tiên và `locations[0]` là location đầu tiên của nó; số đếm bắt đầu từ 0.

> **Mẹo:** chạy `--validate` sau mỗi lần sửa. Lệnh này an toàn kể cả khi máy chủ đang chạy.

## 4. Cho người khác truy cập {#public}

`127.0.0.1` chỉ nhận kết nối từ chính máy này. Để nhận kết nối từ mạng, hãy lắng nghe trên mọi địa chỉ và thêm tên miền mà mọi người sẽ gõ:

@@code

Request tới một tên không có trong danh sách sẽ nhận `404 Not Found`. Đây là điều hay làm người mới bất ngờ nhất.

## Bước tiếp theo {#next}

- Cài đặt đầy đủ để máy chủ tự chạy cùng hệ thống: [Windows](docs:windows), [Linux](docs:linux) hoặc [Docker](docs:docker).
- Bật [HTTPS](docs:https).
- Chạy [ứng dụng Laravel hoặc Symfony](docs:laravel-symfony), hoặc [PHP truyền thống](docs:php-fpm).
