title: File tĩnh
nav: File tĩnh
description: Phục vụ website hoặc front end đã build, kèm nén và bộ nhớ đệm.
---
## Website cơ bản {#basic}

@@code

Thư mục được trả lời bằng file `index.html` bên trong. Không có trang liệt kê thư mục. Bộ nhớ đệm trình duyệt (`ETag`, `304`) và tải từng phần hoạt động sẵn, không cần thiết lập.

## URL thành file như thế nào {#mapping}

**Toàn bộ** đường dẫn URL được ghép vào `root`, kể cả phần `path` của location:

| `path` | `root` | Request | File |
| --- | --- | --- | --- |
| `/` | `/srv/www/public` | `/img/a.png` | `/srv/www/public/img/a.png` |
| `/build` | `/srv/app/public` | `/build/app.js` | `/srv/app/public/build/app.js` |
| `/favicon.ico` | `/srv/app/public` | `/favicon.ico` | `/srv/app/public/favicon.ico` |

> **Lỗi thường gặp:** `path = "/build"` đi với `root = "/srv/app/public/build"` sẽ tìm `public/build/build/app.js` và trả `404`. Hãy bỏ phần cuối khỏi `root`.

`root` phải là một thư mục. Liên kết bên trong dẫn ra ngoài thư mục này sẽ bị từ chối, nên không ai lần ra được file khác qua đường đó.

## Nén {#compression}

@@code

- `compress` nén nội dung dạng văn bản như HTML, CSS, JavaScript, JSON và SVG ngay khi gửi. Nó cũng dùng được cho location PHP và proxy.
- `precompressed` dùng file bạn đã nén sẵn: `app.js.br`, `app.js.zst` hoặc `app.js.gz` đặt cạnh `app.js`. Cách này không tốn CPU cho mỗi request.

Trình duyệt cho biết nó nhận định dạng nào, và định dạng khớp đầu tiên trong danh sách của bạn được dùng. Ảnh, video và file nén vốn đã nhỏ nên được giữ nguyên.

## Bộ nhớ đệm của trình duyệt {#caching}

Các công cụ build như Vite gắn mã nhận dạng vào tên file, nên những file đó có thể lưu đệm cả năm. Hãy cho chúng một location riêng:

@@code

Đừng làm vậy với `index.html`, vì khách sẽ còn thấy trang cũ sau khi bạn cập nhật.

## Ứng dụng một trang (SPA) {#spa}

Ứng dụng React, Vue và tương tự thường tự xử lý địa chỉ như `/profile/42` trong trình duyệt. Hamster Wheel không có thiết lập trả `index.html` cho đường dẫn lạ, nên mở thẳng địa chỉ đó sẽ nhận `404`. Bạn có thể:

- dùng hash routing, với địa chỉ như `/#/profile/42`;
- tạo sẵn một trang cho mỗi địa chỉ, như các công cụ tạo website tĩnh;
- để ứng dụng phục vụ front end, ví dụ một route Laravel trả về trang đó.
