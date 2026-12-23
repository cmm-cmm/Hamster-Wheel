title: Tài liệu Hamster Wheel
nav: Tổng quan
description: Cách cài Hamster Wheel, đưa website hoặc ứng dụng PHP lên đó và giữ cho nó chạy ổn định.
---
Hamster Wheel là máy chủ web cho Windows và Linux. Một chương trình duy nhất phục vụ file của bạn, chạy ứng dụng PHP, lo phần HTTPS và chuyển request tới dịch vụ khác. Bạn mô tả website trong một file văn bản, `hamster.toml`.

Mới dùng lần đầu? Hãy đi từ [bắt đầu nhanh](docs:quick-start): chỉ mất vài phút và chưa cần cấu hình gì.

## Bạn muốn chạy gì? {#choose}

| Bạn có | Dùng | Hướng dẫn |
| --- | --- | --- |
| HTML, CSS, ảnh, front end đã build | `static` | [File tĩnh](docs:static-files) |
| Ứng dụng Laravel, Symfony hoặc PSR-15 | `php_worker` | [Laravel và Symfony](docs:laravel-symfony) |
| WordPress, wiki hoặc PHP truyền thống | `fastcgi` | [PHP-FPM và PHP truyền thống](docs:php-fpm) |
| Dịch vụ HTTP viết bằng Node, Go, Python... | `proxy` | [Reverse proxy](docs:reverse-proxy) |

Một máy chủ làm được tất cả cùng lúc, mỗi phần ở một tên miền hoặc đường dẫn riêng. Trang [cấu hình](docs:configuration) giải thích cách ghép chúng lại.

Với ứng dụng PHP, hãy đặt thêm [số worker và bộ nhớ](docs:php-workers): nếu không đặt gì, bạn chỉ có một worker với 128 MB.

## Bạn muốn chạy ở đâu? {#platform}

- [Windows](docs:windows): một file ZIP, không phải cài thêm gì.
- [Linux](docs:linux): gói `.deb` cho Debian và Ubuntu, hoặc `.tar.gz` cho các bản khác.
- [Docker](docs:docker): image có sẵn trên Docker Hub.

Tất cả đều dành cho bộ xử lý Intel và AMD 64-bit (x86-64).

## Nên biết trước khi bắt đầu {#before-you-start}

- **Không kèm PHP.** Bạn chỉ cần PHP khi chạy ứng dụng PHP. Hamster Wheel được kiểm thử với PHP 8.3 và 8.5. Nếu dùng PHP 8.5, hãy cài bản 8.5.12 trở lên vì các bản cũ hơn có lỗ hổng bảo mật trong chính PHP.
- **Không tự cấp chứng chỉ.** Bạn dùng chứng chỉ sẵn có, hoặc lấy miễn phí từ Let's Encrypt bằng Certbot. Xem [HTTPS](docs:https#lets-encrypt).
- **Không đọc file `.htaccess`.** Các luật của Apache phải viết lại trong `hamster.toml`. Xem [PHP-FPM và PHP truyền thống](docs:php-fpm#htaccess).

## Cần trợ giúp {#help}

- Có gì đó không chạy: xem [xử lý sự cố](docs:troubleshooting) trước.
- Mọi thiết lập, kèm giá trị mặc định và giới hạn: [hamster.reference.toml](gh:doc/hamster.reference.toml).
- Gặp lỗi hoặc cần tính năng mới: [tạo issue trên GitHub](https://github.com/cmm-cmm/Hamster-Wheel/issues).
- Phát hiện lỗ hổng bảo mật: báo riêng theo hướng dẫn trong [SECURITY.md](gh:SECURITY.md).
