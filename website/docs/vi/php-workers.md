title: PHP worker và bộ nhớ
nav: PHP worker và bộ nhớ
description: Bạn có gì khi không đặt gì, cách đặt số worker và bộ nhớ cho mỗi worker, chọn giá trị theo cỡ máy và cách kiểm tra.
---
## Khi bạn không đặt gì {#default}

**1 worker, với 128 MB.** Điều này đúng với mọi ứng dụng PHP chạy qua `php_worker`, dù có dùng Docker hay không.

| | Giá trị | Do đâu |
| --- | --- | --- |
| Số worker | 1 | Hamster Wheel. Mỗi worker xử lý **một request tại một thời điểm** |
| Bộ nhớ mỗi worker | 128 MB | PHP, khi không có `php.ini` nào đặt khác. Image PHP chính thức không có sẵn file này |

Mức đó đủ để chạy thử. Khi có khách thật, mọi người phải chờ sau cùng một worker, và khi đã có 8 request đang chờ thì các request tiếp theo nhận `503`. Vì vậy hãy đặt cả hai trước khi mở cho mọi người.

## Xem phiên bản trước {#version}

@@code
@@ # Docker, with your image's name => # Docker, với tên image của bạn
@@ # Linux and Windows => # Linux và Windows

> **Các bản tới 1.0.1 chưa có những thiết lập bên dưới.** Chúng bỏ qua hai biến môi trường mà không báo gì, và từ chối `workers = "auto"` cùng `memory_limit` trong file. Hãy dùng [cách đặt cho bản 1.0.1](#older), hoặc nâng cấp.

## Docker {#docker}

Đặt hai biến môi trường khi chạy container. Không cần sửa `hamster.toml` hay build lại image.

@@code

Trong Docker Compose:

@@code

`my-app` là image của bạn, có sẵn PHP và ứng dụng. Image Hamster Wheel không có PHP; trang [Docker](docs:docker#laravel) hướng dẫn cách build. Sau khi đổi giá trị, hãy chạy lại container.

## Không dùng Docker {#file}

Trên Linux và Windows, ghi cả hai vào `hamster.toml`:

@@code

Rồi khởi động lại máy chủ. Reload không đổi được hai giá trị này.

## Hai thiết lập {#settings}

| Biến môi trường | Trong `hamster.toml` | Giá trị |
| --- | --- | --- |
| `HAMSTER_PHP_WORKERS` | `workers` | `1` tới `64`, hoặc `auto` |
| `HAMSTER_PHP_MEMORY_LIMIT` | `memory_limit` | `16M` tới `1024G`, hoặc `-1` nếu không giới hạn |

- **Biến môi trường được ưu tiên** hơn file, và file hơn mặc định. Biến để trống coi như không đặt.
- **`auto`** cho hai worker mỗi nhân CPU, trong phạm vi ba phần tư bộ nhớ. Nó theo `--cpus` và `--memory` của container. Nếu không có hai giới hạn này, nó tính cả máy, kể cả phần bộ nhớ mà cơ sở dữ liệu của bạn cần.
- **Viết `256M`, không viết `256MB`.** Máy chủ từ chối giá trị không dùng được và nói rõ lý do.

## Chọn giá trị theo cỡ máy {#sizes}

Bộ nhớ là cho mỗi worker. Cột cuối là số worker mà `auto` cho.

| Máy chủ | Bộ nhớ | Số worker |
| --- | --- | --- |
| 1 CPU, 512 MB | `128M` | 2 |
| 1 CPU, 1 GB | `256M` | 2 |
| 2 CPU, 2 GB | `256M` | 4 |
| 2 CPU, 4 GB | `256M` | 4 |
| 4 CPU, 4 GB | `256M` | 8 |
| 4 CPU, 8 GB | `512M` | 8 |
| 8 CPU, 16 GB | `512M` | 16 |

Bắt đầu từ đó rồi điều chỉnh:

- **Các trang chủ yếu chờ** cơ sở dữ liệu hoặc dịch vụ khác: đặt một số lớn hơn thay cho `auto`, ví dụ gấp đôi.
- **Có trang cần nhiều bộ nhớ**, như xuất dữ liệu hoặc xử lý ảnh: tăng bộ nhớ, và giảm số worker nếu không còn đủ chỗ cho cả hai.
- **Giữ số worker × bộ nhớ thấp hơn bộ nhớ của máy.** Thiết lập bộ nhớ là mức trần, không phải phần giữ trước: worker lúc rảnh dùng ít hơn nhiều. Nhưng khi hết bộ nhớ, hệ thống sẽ dừng worker ngay giữa request.

## Kiểm tra giá trị đang chạy {#check}

Máy chủ ghi các giá trị đang dùng vào log lúc khởi động:

@@code
@@ # Linux service => # Service trên Linux

@@code

Trong log đây là một dòng, ở đây được ngắt cho vừa màn hình. Dòng này cho biết số worker, bộ nhớ mỗi worker và mỗi giá trị đến từ đâu. Nếu thấy `the default; not set`, nghĩa là thiết lập của bạn chưa tới được máy chủ.

Xem container thực sự dùng bao nhiêu bộ nhớ:

@@code

## Các dấu hiệu thường gặp {#signs}

| Bạn thấy | Nghĩa là | Cách xử lý |
| --- | --- | --- |
| Các trang tải lần lượt từng trang | Chỉ có một worker | Đặt `workers` |
| `503` kèm `PHP Worker Queue Full`, log có `is full` | Mọi worker đều bận và hàng đợi đã đầy | Tìm trang chậm, rồi tăng số worker |
| `502` kèm `PHP Worker Unavailable`, hoặc trang `500`, và log có `Allowed memory size of ... bytes exhausted` | Một request cần nhiều hơn phần bộ nhớ của nó | Tăng bộ nhớ, hoặc để trang dùng ít hơn |
| Log có `out of memory` và `SIGKILL` | Container hoặc máy chủ hết bộ nhớ | Giảm số worker, giảm bộ nhớ mỗi worker, hoặc dùng container lớn hơn |
| `may need more memory than there is` lúc khởi động | Số worker × bộ nhớ lớn hơn giới hạn | Giảm một trong hai trước khi sự cố xảy ra |
| `504` kèm `PHP Worker Execution Timeout` | Trang chạy lâu hơn `request_timeout` | Không phải do bộ nhớ. Xem [các thiết lập hữu ích](docs:laravel-symfony#settings) |

## Cách đặt cho bản 1.0.1 {#older}

Ghi số worker vào `hamster.toml`:

@@code

Đặt bộ nhớ trong PHP. Trong `Dockerfile`, phía trên dòng `USER`:

@@code

Nếu không dùng Docker, sửa `memory_limit` trong file `php.ini` mà lệnh `php --ini` chỉ ra. Sau đó build lại image và chạy container mới, hoặc khởi động lại máy chủ.
