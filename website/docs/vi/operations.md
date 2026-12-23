title: Vận hành
nav: Vận hành
description: Reload, dừng, log, kiểm tra sức khỏe và số liệu cho máy chủ đang sử dụng.
---
## Reload hay khởi động lại {#reload}

Reload áp dụng `hamster.toml` đã sửa mà không ngắt kết nối. Hãy kiểm tra file trước:

| Hệ thống | Kiểm tra rồi reload |
| --- | --- |
| Service trên Linux | `sudo hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate` rồi `sudo systemctl reload hamster-wheel` |
| Docker | `docker exec hamster-wheel hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate` rồi `docker kill -s USR1 hamster-wheel` |
| Windows | `.\hamster-wheel.exe --config hamster.toml --validate` rồi `.\hamster-wheel.exe --config hamster.toml --control reload` |

| Reload thay đổi được | Phải khởi động lại nếu đổi |
| --- | --- |
| Host, alias, `deny_paths`, `deny_names` | Địa chỉ và cổng, hầu hết thiết lập HTTPS |
| Location static, redirect và `not_found` | PHP worker, đích FastCGI và proxy |
| Nén, header phản hồi, ba thời gian chờ trong `[server]` | File log, thiết lập admin và control |
| `redirect_cleartext`, `level` của log, request ID | `max_connections`, `max_body_memory` |

Nếu file có lỗi hoặc cần khởi động lại, reload bị từ chối và máy chủ chạy tiếp với cấu hình cũ. Thông báo cho biết vướng ở đâu:

@@code

Trên Linux và trong Docker, thông báo này nằm trong log.

Reload không nạp code PHP mới. Xem [sau khi triển khai code mới](docs:laravel-symfony#deploy).

## Dừng đúng cách {#stop}

`Ctrl+C`, `systemctl stop`, `docker stop` và `--control stop` đều làm như nhau: ngừng nhận kết nối, để các request hiện tại hoàn tất, rồi kết thúc PHP worker. Docker mặc định chỉ đợi 10 giây, nên hãy dùng `docker stop -t 30` hoặc `stop_grace_period`.

## Kiểm tra sức khỏe và số liệu {#health}

@@code

| Địa chỉ | Trả lời |
| --- | --- |
| `/health` | `200` chừng nào máy chủ còn chạy |
| `/ready` | `200` khi nhận được request; `503` khi đang dừng hoặc khi một ứng dụng PHP không còn tiến trình nào hoạt động |
| `/metrics` | Số liệu cho [Prometheus](https://prometheus.io) |

Dùng `/health` để quyết định có khởi động lại không, và `/ready` để quyết định có gửi request tới không. Cổng này không có mật khẩu: hãy giữ nó ở `127.0.0.1` hoặc mạng nội bộ.

Những số liệu đáng đặt cảnh báo:

| Số liệu | Để ý khi |
| --- | --- |
| `hamster_requests_total{status="5xx"}` | Lỗi tăng lên |
| `hamster_php_pool_workers{state="live"}` | Ít hơn `state="target"` |
| `hamster_php_pool_workers{state="idle_ready"}` | Phần lớn thời gian là `0`: mọi worker đều bận |
| `hamster_php_pool_execution_timeouts_total` | Tăng dù chỉ một: có request quá chậm |
| `hamster_proxy_upstream_down` | Bằng `1`: một dịch vụ không trả lời |
| `hamster_tls_certificate_expiry_days` | Dưới 14 ngày |
| `hamster_connections_active` | Gần bằng `hamster_connections_limit` |

## Log {#logs}

Mặc định, thông báo của máy chủ hiện ra màn hình, journal của systemd hoặc `docker logs`, còn các request không được ghi lại. Để ghi cả hai ra file:

@@code

- **Log máy chủ:** khởi động, dừng, reload, lỗi PHP và dịch vụ bị lỗi.
- **Log truy cập:** mỗi request một dòng JSON, gồm địa chỉ, trạng thái, kích thước và thời gian. Phần query string bị bỏ ra vì có thể chứa mật khẩu hoặc token.
- **Request ID:** mỗi request có một mã, trả về trong header `X-Request-Id`, ghi vào log truy cập và chuyển cho ứng dụng. Nhờ đó bạn lần theo được lỗi của một khách qua cả ba nơi.
- **Xoay vòng:** khi đạt `rotate_bytes`, file được đổi thành `server.log.1`, và `keep` file cũ được giữ lại. Thư mục phải có sẵn.

Trong Docker, bỏ `path` để Docker thu thập nội dung.

Tìm request bị lỗi trong log truy cập bằng [jq](https://jqlang.org):

@@code

## Đứng sau load balancer {#load-balancer}

- Cho load balancer kiểm tra sức khỏe ở `/ready`. Gắn cổng admin vào một địa chỉ nội bộ mà nó truy cập được.
- Nếu load balancer lo HTTPS, hãy tắt `redirect_cleartext`.
- PHP thấy địa chỉ của load balancer thay vì của khách. Hãy khai báo proxy tin cậy của framework, như `trustProxies` trong Laravel, là địa chỉ của load balancer.

## Trước khi mở cho mọi người {#checklist}

- `--validate` đạt ngay trên máy chủ thật.
- HTTP chuyển hướng sang HTTPS, và đã thử gia hạn chứng chỉ một lần.
- Các thư mục riêng tư trả `404` khi mở bằng trình duyệt.
- Với PHP worker, log máy chủ ghi đúng [số worker và bộ nhớ](docs:laravel-symfony#workers) bạn muốn.
- Không truy cập được cổng admin từ internet.
- Log được ghi và xoay vòng.
- Máy chủ tự chạy lại sau khi khởi động lại máy.
- Bạn có bản sao lưu của `hamster.toml`, ứng dụng và dữ liệu của nó.

## Phiên bản và nâng cấp {#versions}

Bản 1.0 cam kết rằng cấu hình, lệnh, số liệu và định dạng log của bạn tiếp tục dùng được với mọi bản 1.x. Chương trình và thư mục `php-worker` đi kèm phải luôn cùng phiên bản. Cách nâng cấp: [Windows](docs:windows#upgrade), [Linux](docs:linux#upgrade). Với Docker, đổi số phiên bản của image rồi khởi động lại container. Những gì đã thay đổi: [changelog](gh:CHANGELOG.md) (tiếng Anh).
