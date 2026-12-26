title: PHP worker và bộ nhớ
nav: PHP worker và bộ nhớ
description: Bạn có gì khi không đặt gì, cách đặt số worker và bộ nhớ cho mỗi worker, cách bật OPcache và JIT, và cách kiểm tra.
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

## OPcache và JIT {#opcache}

OPcache giữ lại code PHP đã được biên dịch và tối ưu. JIT dịch tiếp những phần chạy nhiều nhất thành mã máy. **PHP tắt cả hai với worker**, vì worker là chương trình dòng lệnh, và image PHP chính thức cũng để nguyên như vậy.

**Cả hai là tùy chọn được đề xuất, không bắt buộc.** Ứng dụng của bạn và Hamster Wheel vẫn chạy khi không có chúng; có chúng thì PHP nhanh hơn.

**Trong Docker,** đặt thêm một biến môi trường:

@@code

**Không dùng Docker,** ghi vào `hamster.toml` rồi khởi động lại máy chủ:

@@code

| Giá trị | Bạn có |
| --- | --- |
| `on` | OPcache |
| `jit` | OPcache và JIT |
| `off` | Không có cả hai, và không nhắc nữa |
| Không đặt | Theo thiết lập của PHP, thường là không có cả hai |

> **Thiết lập này cần bản 1.2.0 trở lên.** Bản 1.1.1 trở về trước bỏ qua biến và từ chối `opcache` trong file. Với các bản đó, hãy dùng [thiết lập của PHP](#opcache-ini).

**JIT cần bản PHP đã vá lỗi bảo mật:** 8.5.14, 8.4.29, 8.3.38, 8.2.37 hoặc 8.6.1 trở lên. Với bản cũ hơn, một worker bị dừng sai thời điểm có thể làm hỏng các worker khác khi chúng dùng chung bộ đệm, như khi bật `prefork`, hoặc trên Windows khi bật OPcache trong `php.ini` ([CVE-2026-150691](https://github.com/php/php-src/security/advisories/GHSA-72xx-jh52-448m)). Khi đó `jit` chỉ bật OPcache, không bật JIT, và log ghi rõ lý do.

### Nhanh hơn bao nhiêu {#opcache-gain}

Số request mỗi giây so với khi tắt OPcache, đo với một ứng dụng Laravel 12 nhỏ trên Linux, PHP 8.5.14, 4 worker và 16 kết nối:

| Trang | OPcache | OPcache và JIT |
| --- | --- | --- |
| `/login` | +3% | +14% |
| Trang chào mừng | +18% | +31% |

Ứng dụng có cơ sở dữ liệu, các phiên bản PHP khác và Windows chưa được đo, nên hãy so sánh trên chính các trang của bạn.

Mỗi worker có bộ đệm riêng, nằm ngoài `memory_limit`: bốn worker cộng lại tăng từ 146 MB lên 228 MB khi bật cả hai. Trên Linux, `prefork = true` cho chúng dùng chung một bộ đệm, và con số đó là 100 MB. Windows dành sẵn 128 MB cho bộ đệm của mỗi worker, thêm 64 MB cho JIT, và hiện ở cột *Commit size*; phần dùng thật ít hơn nhiều.

### Kiểm tra {#opcache-check}

Máy chủ ghi rõ PHP đang chạy thế nào trong log và trong `--validate`, và đề xuất bật OPcache khi nó tắt mà bạn chưa chọn gì. Nó vẫn khởi động trong mọi trường hợp.

@@code

@@code

### Khi bạn sửa code {#opcache-code}

Khi OPcache bật, worker giữ cả những file mà PHP đọc lại ở mỗi request, như template. Hãy [thay các worker](docs:laravel-symfony#deploy) sau mỗi lần sửa. Trên máy phát triển, dùng `off`, hoặc thêm `opcache.revalidate_freq=0` vào `php.ini`, là template vừa sửa hiện ra ngay.

Trên Windows, nếu bật OPcache trong `php.ini`, giữ `opcache.validate_timestamps` ở `1`. Nếu đặt `0`, `reload-workers` vẫn giữ code cũ, và chỉ khởi động lại máy chủ mới nạp code mới.

### Đặt trong PHP {#opcache-ini}

Cách này dùng được với mọi bản Hamster Wheel. Trong `Dockerfile`, phía trên dòng `USER`, rồi build lại image:

@@code

Trên Debian và Ubuntu, đổi đường dẫn theo phiên bản PHP của bạn:

@@code

Trên Windows, ghi `opcache.enable_cli=1` và `opcache.jit=tracing` vào file `php.ini` nằm cạnh `php.exe`, rồi khởi động lại máy chủ. Muốn chỉ dùng OPcache, bỏ các dòng `opcache.jit`. Đừng dùng `opcache.jit=function`: Laravel chạy chậm đi.

Từ bản 1.2.0 trên Windows, hãy dùng [thiết lập ở trên](#opcache) thay cho `php.ini`: mỗi worker có bộ đệm riêng. Với `php.ini`, các worker dùng chung một bộ đệm, và đôi khi PHP làm một worker dừng với mã `0xc0000005` lúc khởi động. Khi đó máy chủ khởi động lại worker và ghi vào log.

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
| Log có `runs without OPcache, which is recommended but optional` | Đây là đề xuất, không phải lỗi | [Bật lên](#opcache) để PHP nhanh hơn, hoặc đặt `off` để không nhắc nữa |
| Log có `out of memory` và `SIGKILL` | Container hoặc máy chủ hết bộ nhớ | Giảm số worker, giảm bộ nhớ mỗi worker, hoặc dùng container lớn hơn |
| `may need more memory than there is` lúc khởi động | Số worker × bộ nhớ lớn hơn giới hạn | Giảm một trong hai trước khi sự cố xảy ra |
| `504` kèm `PHP Worker Execution Timeout` | Trang chạy lâu hơn `request_timeout` | Không phải do bộ nhớ. Xem [các thiết lập hữu ích](docs:laravel-symfony#settings) |

## Cách đặt cho bản 1.0.1 {#older}

Ghi số worker vào `hamster.toml`:

@@code

Đặt bộ nhớ trong PHP. Trong `Dockerfile`, phía trên dòng `USER`:

@@code

Nếu không dùng Docker, sửa `memory_limit` trong file `php.ini` mà lệnh `php --ini` chỉ ra. Sau đó build lại image và chạy container mới, hoặc khởi động lại máy chủ.
