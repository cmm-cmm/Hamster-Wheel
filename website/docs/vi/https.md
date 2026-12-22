title: HTTPS, HTTP/2 và HTTP/3
nav: HTTPS và HTTP/3
description: Thêm chứng chỉ, chuyển khách từ HTTP sang HTTPS, gia hạn không gián đoạn và bật HTTP/3.
---
## Bật HTTPS {#enable}

Bạn cần file chứng chỉ có đủ chuỗi (full chain) và private key của nó, đều ở định dạng PEM.

@@code

Các tên trong `names` phải có trong chứng chỉ, và mỗi tên bạn phục vụ cũng phải là `name` hoặc alias của một host. Chứng chỉ cho `*.example.com` có thể ghi là `"*.example.com"`, nhưng host vẫn phải ghi rõ từng tên.

Máy chủ không khởi động nếu chứng chỉ đã hết hạn hoặc private key không khớp, và cho biết file nào sai.

## Chuyển khách từ HTTP sang HTTPS {#redirect}

`redirect_cleartext = true` trả lời mọi request HTTP bằng lệnh chuyển hướng vĩnh viễn tới cùng địa chỉ đó qua HTTPS. Cổng được dùng là cổng trong `[server.tls]`. Nếu đứng sau Docker hoặc router, hãy giữ nguyên số cổng đó ở bên ngoài.

Nếu phía trước có load balancer lo HTTPS và chuyển tiếp HTTP thường, hãy tắt thiết lập này và để load balancer chuyển hướng. Nếu không, mọi request sẽ bị chuyển hướng vòng lặp.

## Chứng chỉ miễn phí từ Let's Encrypt {#lets-encrypt}

Hamster Wheel không tự xin chứng chỉ. [Certbot](https://certbot.eff.org) chạy bên cạnh làm tốt việc này. Trên Linux:

**1. Bắt đầu chỉ với HTTP**, phục vụ website ở cổng 80. Tên miền phải trỏ sẵn về máy chủ này.

**2. Xin chứng chỉ.** `-w` là thư mục `root` của website:

@@code

**3. Chép chứng chỉ cho service.** Thư mục của Certbot chỉ root mới đọc được. Lưu nội dung sau thành `/etc/letsencrypt/renewal-hooks/deploy/hamster-wheel.sh`:

@@code

@@code

**4. Thêm phần HTTPS** ở trên vào `hamster.toml`, rồi khởi động lại: `sudo systemctl restart hamster-wheel`.

Certbot tự gia hạn, sau đó script chép file mới và nạp chúng mà không ngắt kết nối. Việc gia hạn vẫn hoạt động khi `redirect_cleartext` đang bật, vì Let's Encrypt đi theo lệnh chuyển hướng.

## Nạp chứng chỉ đã gia hạn {#renew}

Thay file tại đúng đường dẫn cũ, rồi chạy:

| Hệ thống | Lệnh |
| --- | --- |
| Service trên Linux | `sudo systemctl kill -s HUP --kill-whom=main hamster-wheel` |
| Docker | `docker kill -s HUP hamster-wheel` |
| Windows | `.\hamster-wheel.exe --config hamster.toml --control reload-certificates` |

Nếu file mới bị hỏng, chứng chỉ cũ vẫn được dùng và log cho biết lý do.

## Nhiều chứng chỉ {#several}

Lặp lại khối cấu hình cho từng chứng chỉ. Máy chủ chọn theo tên mà trình duyệt yêu cầu:

@@code

## HTTP/2 và HTTP/3 {#http3}

HTTP/2 bật sẵn cùng HTTPS. HTTP/3 mặc định tắt, vì một trong các thư viện mà nó dựa vào còn khá mới. Để bật:

@@code

HTTP/3 dùng UDP, nên ngoài TCP bạn phải mở **cổng UDP 443** trên tường lửa. Trình duyệt biết về HTTP/3 từ phản hồi đầu tiên và tự chuyển sang; nếu UDP bị chặn, chúng dùng tiếp HTTP/2.

## Thiết lập chặt hơn {#strict}

`min_version = "1.3"` từ chối TLS 1.2, khiến một số thiết bị cũ không vào được. Nếu chỉ muốn nhận client có chứng chỉ do bạn cấp, ví dụ cho API nội bộ, hãy dùng `[server.tls.client_auth]`. Cả hai được mô tả trong [TLS options](gh:doc/TLS_OPTIONS.md) (tiếng Anh).

## Kiểm tra {#test}

@@code

Lệnh đầu phải trả `200`, lệnh sau trả `308` với `Location` bắt đầu bằng `https://`. Nếu gặp `421 Misdirected Request`, tên bạn hỏi không nằm trong `names` của chứng chỉ.
