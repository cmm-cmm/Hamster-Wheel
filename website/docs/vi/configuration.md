title: Cấu hình
nav: Cấu hình
description: hamster.toml được sắp xếp thế nào, một request tìm tới đúng nơi xử lý ra sao, và những thiết lập hầu hết website đều cần.
---
Mọi thứ nằm trong một file, thường là `hamster.toml`, theo định dạng [TOML](https://toml.io). Thiết lập nào cũng có giá trị mặc định nên bạn chỉ viết những gì mình cần. Trang này giải thích cấu trúc; [hamster.reference.toml](gh:doc/hamster.reference.toml) liệt kê mọi thiết lập kèm giá trị mặc định và giới hạn.

## Ba phần của file {#structure}

@@code
@@ # 1. The server: where it listens => # 1. Máy chủ: lắng nghe ở đâu
@@ # 2. A host: which domain this is for => # 2. Host: dành cho tên miền nào
@@ # 3. Locations: what to do with each path of that domain => # 3. Location: làm gì với từng đường dẫn của tên miền đó

- Hai dấu ngoặc vuông, `[[hosts]]`, thêm một mục vào danh sách. Lặp lại để có thêm tên miền.
- Một `[[hosts.locations]]` thuộc về `[[hosts]]` ở phía trên nó, và `[hosts.locations.proxy]` thuộc về location phía trên nó. Thứ tự là quan trọng.
- Đường dẫn tương đối được tính từ nơi đặt file cấu hình.
- Thiết lập lạ hoặc viết sai tên sẽ báo lỗi, không bị bỏ qua.

## Host nào trả lời {#hosts}

Tên miền trên thanh địa chỉ phải trùng với một `name` hoặc `alias`. Không phân biệt chữ hoa chữ thường, và không xét số cổng. Request tới tên khác sẽ nhận `404 Not Found`.

Không có ký tự đại diện: hãy ghi rõ từng tên miền phụ. Muốn thử bằng địa chỉ IP, thêm địa chỉ đó vào `aliases`, hoặc cho một host trả lời mọi tên còn lại bằng `default = true` dưới `[[hosts]]` của nó.

## Location nào trả lời {#locations}

`path` khớp dài nhất sẽ được chọn, bất kể thứ tự trong file. So khớp theo từng phần trọn vẹn của đường dẫn: `/api` khớp `/api` và `/api/users`, nhưng không khớp `/apix`. Không hỗ trợ biểu thức chính quy.

| `handler` | Làm gì |
| --- | --- |
| `static` | Phục vụ file. Xem [file tĩnh](docs:static-files) |
| `php_worker` | Giữ ứng dụng PHP luôn chạy. Xem [Laravel và Symfony](docs:laravel-symfony) |
| `fastcgi` | Chạy PHP qua PHP-FPM hoặc `php-cgi`. Xem [PHP truyền thống](docs:php-fpm) |
| `proxy` | Chuyển request tới dịch vụ HTTP khác. Xem [reverse proxy](docs:reverse-proxy) |
| `redirect` | Đưa trình duyệt sang địa chỉ khác |
| `not_found` | Luôn trả `404`, để đóng một đường dẫn |

## Nhiều website trên một máy chủ {#several-sites}

@@code

## Chuyển hướng địa chỉ cũ {#redirects}

@@code

Phần còn lại của địa chỉ được giữ nguyên: `old-example.com/about?x=1` chuyển tới `https://example.com/about?x=1`. Đặt `keep_path = false` nếu muốn đưa mọi người về cùng một trang. Để chuyển khách từ HTTP sang HTTPS, hãy dùng [`redirect_cleartext`](docs:https#redirect).

## Giữ kín file riêng tư {#deny}

@@code

`deny_paths` đóng một đường dẫn và mọi thứ bên dưới; `deny_names` đóng một tên file ở mọi thư mục. Cả hai đều trả `404` và được xét trước mọi location.

File và thư mục bắt đầu bằng dấu chấm, như `.env` và `.git`, không bao giờ được gửi ra, trừ `/.well-known`. Mã nguồn của file `.php` cũng không bao giờ được gửi.

Cách bảo vệ tốt nhất là trỏ `root` vào thư mục `public` chỉ chứa những file công khai.

## Thêm header vào phản hồi {#headers}

@@code

Các header này được đặt cho mọi phản hồi của location đó và thay giá trị cùng tên do ứng dụng đặt. Chỉ thêm `Strict-Transport-Security` khi HTTPS đã chạy ổn định, vì trình duyệt sẽ ghi nhớ nó.

## Những giới hạn nên biết {#limits}

| Thiết lập trong `[server]` | Mặc định | Ý nghĩa |
| --- | --- | --- |
| `max_connections` | 1024 | Số kết nối mở cùng lúc. Mỗi kết nối là một file đang mở; khi hệ thống cho phép ít hơn, log báo lúc khởi động, và `--ulimit nofile=65536:65536` (Docker) hoặc `LimitNOFILE=` (systemd) nâng giới hạn. Khi đã đủ số, kết nối rảnh lâu nhất được đóng để nhường khách mới |
| `header_read_timeout` | 30 giây | Thời gian để nhận phần đầu của request |
| `body_read_timeout` | 30 giây | Khoảng im lặng dài nhất khi đang tải lên |
| `write_progress_timeout` | 30 giây | Thời gian tối đa client không nhận thêm dữ liệu |
| `max_body_memory` | 64 MiB | Bộ nhớ cho nội dung request đang chuyển tới PHP worker |

## Kiểm tra và áp dụng {#validate}

@@code

Lệnh này kiểm tra đường dẫn, chứng chỉ và mọi thiết lập, không khởi động gì. Nó không thể biết cổng còn trống hay không, PHP có chạy được hay không, hoặc dịch vụ khác có trả lời hay không. Sau đó hãy [reload hoặc khởi động lại](docs:operations#reload) máy chủ.
