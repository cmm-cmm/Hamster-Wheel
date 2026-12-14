import sys, os, http.server, socketserver
port, name = int(sys.argv[1]), sys.argv[2]
flag = os.path.join(os.path.dirname(os.path.abspath(__file__)), f"{name}.down")
class H(http.server.BaseHTTPRequestHandler):
    protocol_version="HTTP/1.1"
    def do_GET(self):
        if self.path.startswith("/health"):
            code = 503 if os.path.exists(flag) else 200
            b = (b"down\n" if code == 503 else b"ok\n")
        else:
            code, b = 200, (name+"\n").encode()
        self.send_response(code); self.send_header("Content-Length",str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self,*a): pass
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads=True; allow_reuse_address=True
S(("127.0.0.1",port),H).serve_forever()
