title: Reverse proxy
nav: Reverse proxy
description: Đặt Hamster Wheel phía trước dịch vụ HTTP viết bằng Node, Go, Python..., có WebSocket và nhiều máy chủ phía sau.
---
## Chuyển request tới một dịch vụ {#basic}

@@code

Đường dẫn được chuyển nguyên vẹn. Location có `path = "/api"` gửi `/api/users` tới dịch vụ thành `/api/users`, không phải `/users`.

Dịch vụ phải dùng HTTP thường; địa chỉ `https://` không được chấp nhận. Tên máy chỉ được tra một lần khi máy chủ khởi động, nên hãy khởi động lại nếu địa chỉ của nó thay đổi.

## File lấy từ đĩa, còn lại từ dịch vụ {#mixed}

@@code

## WebSocket {#websocket}

WebSocket mặc định tắt cho tới khi bạn cho phép:

@@code

Bạn cần nó cho Socket.IO, Laravel Reverb và tính năng tự tải lại của các máy chủ phát triển. `websocket_max_connections` ngăn các kết nối dài chiếm hết chỗ trên máy chủ. WebSocket chạy trên HTTP/1.1, và trình duyệt tự dùng giao thức này cho nó.

## Nhiều bản sao của một dịch vụ {#several}

@@code

Các request được chia lần lượt. Nếu một bản sao từ chối kết nối, request chuyển sang bản kế tiếp và bản lỗi bị bỏ qua trong `fail_timeout` giây. Request có thể đã tới một bản sao thì không bao giờ được gửi lại, nên một đơn hàng không thể bị đặt hai lần.

Với `health_check`, mỗi bản sao được hỏi `path` vài giây một lần. Hai lần lỗi liên tiếp thì bị loại khỏi lượt, hai lần thành công thì được đưa trở lại.

## Dịch vụ nhìn thấy gì {#headers}

| Header | Giá trị |
| --- | --- |
| `Host` | Tên khách đã dùng. Đặt `preserve_host = false` để gửi tên của chính dịch vụ |
| `X-Forwarded-For` | Địa chỉ của khách |
| `X-Forwarded-Proto` | `https` hoặc `http` |
| `X-Forwarded-Host` | Tên khách đã dùng |

Giá trị do khách tự gửi trong các header này bị xóa, nên dịch vụ có thể tin chúng. Nếu có proxy khác đứng trước Hamster Wheel, `X-Forwarded-For` chứa địa chỉ của proxy đó.

## Thời gian chờ {#timeouts}

| Thiết lập | Mặc định | Ý nghĩa |
| --- | --- | --- |
| `connect_timeout` | 5 giây | Thời gian mở kết nối |
| `response_header_timeout` | 30 giây | Thời gian tới khi dịch vụ bắt đầu trả lời |
| `progress_timeout` | 30 giây | Khoảng im lặng dài nhất giữa request hoặc phản hồi |

Với báo cáo chạy lâu, tăng `response_header_timeout`. Với luồng sự kiện trực tiếp, tăng `progress_timeout` hoặc để dịch vụ gửi gì đó đều đặn.
