<?php

declare(strict_types=1);

const HAMSTER_PROTOCOL_VERSION = 3;
const HAMSTER_MAX_FRAME = 8 * 1024 * 1024;
const HAMSTER_MAX_HEADERS = 128;
const HAMSTER_READY = 1;
const HAMSTER_REQUEST = 2;
const HAMSTER_RESPONSE = 3;
const HAMSTER_SHUTDOWN = 4;
const HAMSTER_SHUTDOWN_ACK = 5;
// Only when the server set HAMSTER_RESPOND_BEFORE_CLEANUP=1: a response sent
// before the request's cleanup, then CLEANUP_DONE once the cleanup succeeded.
// The server keeps the worker busy in between and rejects both kinds otherwise.
const HAMSTER_RESPONSE_BEFORE_CLEANUP = 6;
const HAMSTER_CLEANUP_DONE = 7;
// A response larger than one frame goes as PART frames ending in a LAST_PART.
// Each carries the next slice of the RESPONSE payload after its kind byte;
// the server joins the slices back into one payload, up to its
// php.max_response_size (HAMSTER_MAX_RESPONSE_SIZE).
const HAMSTER_PART = 8;
const HAMSTER_LAST_PART = 9;
const HAMSTER_PART_BYTES = HAMSTER_MAX_FRAME - 1;
// Only when the server set HAMSTER_PREFORK=1 (php.prefork, Linux): the
// process that boots the application answers ZYGOTE_READY instead of READY,
// then forks one worker for each FORK the server sends and answers FORKED
// with that worker's PID. See hamster_ready().
const HAMSTER_ZYGOTE_READY = 10;
const HAMSTER_FORK = 11;
const HAMSTER_FORKED = 12;
// A streamed response, for a body of unknown length sent as it is made (SSE,
// token streaming): STREAM_HEAD carries the RESPONSE fields with any first
// bytes as its body, then STREAM_CHUNK frames (kind, u64 request ID, data) of
// any number and one STREAM_END (kind, u64 request ID), sent once the worker
// is ready for its next request. Each frame must follow the last within the
// server's php.request_timeout. The server sends CANCEL (kind, u64 request
// ID) when the client has gone; the worker may stop early but still ends the
// stream. See hamster_stream_start().
const HAMSTER_STREAM_HEAD = 13;
const HAMSTER_STREAM_CHUNK = 14;
const HAMSTER_STREAM_END = 15;
const HAMSTER_CANCEL = 16;
// Only when the server set HAMSTER_RING_FD (Linux): a streamed chunk written
// to the worker's stream ring, announced by request ID, position and length.
const HAMSTER_STREAM_CHUNK_SHARED = 19;
/** The ring file's header page; data position p lives at 4096 + p % size. */
const HAMSTER_RING_HEADER = 4096;
/** The most data one STREAM_CHUNK carries: the frame less kind and ID. */
const HAMSTER_STREAM_CHUNK_BYTES = HAMSTER_MAX_FRAME - 9;
/** How often, at most, a stream write looks for a CANCEL: 20 ms. */
const HAMSTER_CANCEL_CHECK_NS = 20_000_000;
// Only when the server set HAMSTER_BODY_FD (Linux): a RESPONSE, or a
// RESPONSE_BEFORE_CLEANUP, whose fields end at the body length; the body is
// written at the start of that descriptor, an in-memory file the server
// reads it back from. hamster_write_frame() sends a HamsterLargeResponse
// this way by itself.
const HAMSTER_RESPONSE_SHARED = 17;
const HAMSTER_RESPONSE_SHARED_BEFORE_CLEANUP = 18;
/** Bodies of this size, up to HAMSTER_SHARED_BODY_MAX, use the shared body file. */
const HAMSTER_SHARED_BODY_MIN = 64 * 1024;
/** The server reads a shared body in one call, so it stays short: 2 MiB. */
const HAMSTER_SHARED_BODY_MAX = 2 * 1024 * 1024;

/** @return resource */
function hamster_open_worker_stdin()
{
    if (PHP_OS_FAMILY !== 'Windows') {
        $stream = fopen('php://stdin', 'rb');
        if ($stream === false) {
            throw new RuntimeException('cannot open php://stdin');
        }
        return $stream;
    }

    $context = stream_context_create(['pipe' => ['blocking' => true]]);
    if (!is_resource($context)) {
        throw new RuntimeException('cannot create blocking stdin pipe context');
    }

    error_clear_last();
    $stream = @fopen('php://stdin', 'rb', false, $context);
    if ($stream === false) {
        $error = error_get_last();
        $detail = is_array($error) && isset($error['message'])
            ? ': ' . $error['message']
            : '';
        throw new RuntimeException('cannot open php://stdin with blocking pipe context' . $detail);
    }

    $metadata = stream_get_meta_data($stream);
    if (($metadata['stream_type'] ?? null) !== 'STDIO' || ($metadata['blocked'] ?? false) !== true) {
        fclose($stream);
        throw new RuntimeException('php://stdin did not initialize as a blocking STDIO stream');
    }

    return $stream;
}

function hamster_read_exact($stream, int $length): ?string
{
    // One fread nearly always returns all of it from the stream's buffer;
    // the loop below is for the rest.
    $result = fread($stream, $length);
    if ($result === false) {
        throw new RuntimeException('stdin read failed');
    }
    while (strlen($result) < $length) {
        $chunk = fread($stream, $length - strlen($result));
        if ($chunk === false) {
            throw new RuntimeException('stdin read failed');
        }
        if ($chunk === '') {
            if (feof($stream)) {
                return $result === '' ? null : throw new RuntimeException('truncated input');
            }
            continue;
        }
        $result .= $chunk;
    }
    return $result;
}

function hamster_write_all($stream, string $bytes): void
{
    // The first write passes the string itself: a pipe or socket nearly
    // always takes all of it, and only a retry needs the substring copy.
    $written = fwrite($stream, $bytes);
    $offset = 0;
    while (true) {
        if ($written === false || $written === 0) {
            throw new RuntimeException('stdout write failed');
        }
        $offset += $written;
        if ($offset >= strlen($bytes)) {
            break;
        }
        $written = fwrite($stream, substr($bytes, $offset));
    }
    fflush($stream);
}

function hamster_read_frame($stream): ?string
{
    while (true) {
        $payload = hamster_read_one_frame($stream);
        // A CANCEL that crossed the stream's end on the pipe is stale: the
        // stream it names is over, so the next frame is the one wanted.
        if ($payload === null || ord($payload[0]) !== HAMSTER_CANCEL) {
            return $payload;
        }
        hamster_check_cancel($payload);
    }
}

function hamster_read_one_frame($stream): ?string
{
    $prefix = hamster_read_exact($stream, 4);
    if ($prefix === null) {
        return null;
    }
    $length = unpack('Nlength', $prefix)['length'];
    if ($length < 1 || $length > HAMSTER_MAX_FRAME) {
        throw new RuntimeException("invalid frame length {$length}");
    }
    $payload = hamster_read_exact($stream, $length);
    if ($payload === null) {
        throw new RuntimeException('truncated frame');
    }
    return $payload;
}

/**
 * A RESPONSE too large for one frame, kept as its encoded head and its body.
 * hamster_write_frame() sends it as PART frames cut from the two strings, so
 * the body is never copied into one frame string first: a worker holding a
 * 140 MB page then holds it once, not twice. hamster_encode_response_frame()
 * returns one where hamster_encode_response() would build such a frame.
 */
final class HamsterLargeResponse
{
    public function __construct(public string $head, public string $body)
    {
    }

    public function length(): int
    {
        return strlen($this->head) + strlen($this->body);
    }

    /** $size bytes of the payload head . body, from $offset. */
    public function slice(int $offset, int $size): string
    {
        $headLength = strlen($this->head);
        if ($offset >= $headLength) {
            return substr($this->body, $offset - $headLength, $size);
        }
        if ($offset + $size <= $headLength) {
            return substr($this->head, $offset, $size);
        }
        return substr($this->head, $offset) . substr($this->body, 0, $size - ($headLength - $offset));
    }
}

function hamster_write_frame($stream, string|HamsterLargeResponse $payload): void
{
    if ($payload instanceof HamsterLargeResponse) {
        if (hamster_write_shared($stream, $payload)) {
            return;
        }
        if ($payload->length() <= HAMSTER_MAX_FRAME) {
            hamster_write_frame($stream, "{$payload->head}{$payload->body}");
            return;
        }
        hamster_write_parts($stream, $payload);
        return;
    }
    $length = strlen($payload);
    if ($length > HAMSTER_MAX_FRAME && hamster_is_response($payload)) {
        hamster_write_parts($stream, $payload);
        return;
    }
    if ($length < 1 || $length > HAMSTER_MAX_FRAME) {
        throw new RuntimeException("invalid output frame length {$length}");
    }
    if ($length < HAMSTER_SPLIT_WRITE_BYTES) {
        hamster_write_all($stream, pack('N', $length) . $payload);
        return;
    }
    // Prepending the prefix would copy the whole payload; a second write is
    // cheaper for a large frame. Rust reads the prefix on its own anyway.
    hamster_write_split($stream, $length, $payload);
}

function hamster_is_response(string $payload): bool
{
    $kind = ord($payload[0]);
    return $kind === HAMSTER_RESPONSE || $kind === HAMSTER_RESPONSE_BEFORE_CLEANUP;
}

/** Writes a RESPONSE payload larger than one frame as PART frames. */
function hamster_write_parts($stream, string|HamsterLargeResponse $payload): void
{
    $length = is_string($payload) ? strlen($payload) : $payload->length();
    if ($length > hamster_max_response_size()) {
        throw new RuntimeException("response of {$length} bytes exceeds the server's limit");
    }
    for ($offset = 0; $offset < $length; $offset += HAMSTER_PART_BYTES) {
        $size = min(HAMSTER_PART_BYTES, $length - $offset);
        $kind = $offset + $size === $length ? HAMSTER_LAST_PART : HAMSTER_PART;
        hamster_write_split(
            $stream,
            $size + 1,
            chr($kind),
            is_string($payload) ? substr($payload, $offset, $size) : $payload->slice($offset, $size)
        );
    }
}

/**
 * The largest response payload the server accepts. A server that predates
 * PART frames does not set the variable, and accepts one frame.
 */
function hamster_max_response_size(): int
{
    $configured = getenv('HAMSTER_MAX_RESPONSE_SIZE');
    if ($configured === false || ! ctype_digit($configured)) {
        return HAMSTER_MAX_FRAME;
    }
    return max(HAMSTER_MAX_FRAME, (int) $configured);
}

/**
 * Frames this large are written as prefix and payload, without a copy, and
 * the payload goes to the bulk socket when the server gave one.
 */
const HAMSTER_SPLIT_WRITE_BYTES = 32 * 1024;
/**
 * Only when the server set HAMSTER_BULK_FD (Linux): a length prefix with
 * this bit set says that the frame's payload follows on that descriptor, a
 * socket, instead of on stdout. Small frames stay on stdout, a pipe, which
 * takes small writes cheaply; a socket takes large ones cheaply.
 */
const HAMSTER_BULK_BIT = 0x80000000;

/** @return resource|null The bulk socket, opened once. */
function hamster_bulk_output()
{
    static $socket = false;
    if ($socket === false) {
        $socket = null;
        $fd = getenv('HAMSTER_BULK_FD');
        if (is_string($fd) && ctype_digit($fd)) {
            $opened = @fopen("php://fd/{$fd}", 'wb');
            if ($opened !== false) {
                // PHP writes to a socket stream with a timeout by default:
                // each write that fills the socket returns early and waits
                // in poll(). Without one, a write blocks like one to stdout.
                stream_set_timeout($opened, -1);
                $socket = $opened;
            }
        }
    }
    return $socket;
}

/**
 * Writes a frame of $length bytes whose payload is $parts, in order: on
 * $stream, or, for a large frame from a worker with a bulk socket, the
 * prefix on $stream and the payload on the socket.
 */
function hamster_write_split($stream, int $length, string ...$parts): void
{
    $bulk = hamster_bulk_output();
    if ($bulk === null) {
        hamster_write_all($stream, pack('N', $length));
        foreach ($parts as $part) {
            hamster_write_all($stream, $part);
        }
        return;
    }
    hamster_write_all($stream, pack('N', $length | HAMSTER_BULK_BIT));
    foreach ($parts as $part) {
        hamster_write_all($bulk, $part);
    }
}

// The integer readers unpack at an offset rather than through
// hamster_take(): a request has a few dozen fields and the substring each
// one made was a measurable part of decoding.
function hamster_need(string $bytes, int $offset, int $length): void
{
    if ($offset + $length > strlen($bytes)) {
        throw new RuntimeException("truncated payload at {$offset}");
    }
}

function hamster_u16(string $bytes, int &$offset): int
{
    hamster_need($bytes, $offset, 2);
    $value = unpack('n', $bytes, $offset)[1];
    $offset += 2;
    return $value;
}

function hamster_u8(string $bytes, int &$offset): int
{
    hamster_need($bytes, $offset, 1);
    return ord($bytes[$offset++]);
}

function hamster_u32(string $bytes, int &$offset): int
{
    hamster_need($bytes, $offset, 4);
    $value = unpack('N', $bytes, $offset)[1];
    $offset += 4;
    return $value;
}

function hamster_u64(string $bytes, int &$offset): int
{
    hamster_need($bytes, $offset, 8);
    $parts = unpack('N2', $bytes, $offset);
    $offset += 8;
    return ($parts[1] << 32) | $parts[2];
}

function hamster_take(string $bytes, int &$offset, int $length): string
{
    if ($length < 0 || $offset + $length > strlen($bytes)) {
        throw new RuntimeException("truncated payload at {$offset}");
    }
    $value = substr($bytes, $offset, $length);
    $offset += $length;
    return $value;
}

function hamster_bytes_u16(string $bytes, int &$offset): string
{
    return hamster_take($bytes, $offset, hamster_u16($bytes, $offset));
}

function hamster_bytes_u32(string $bytes, int &$offset): string
{
    return hamster_take($bytes, $offset, hamster_u32($bytes, $offset));
}

// The decoder reads every field in place, without the helper call per field
// that hamster_u16() and friends make: those calls were most of the time a
// worker spent decoding a request.
function hamster_decode_request(string $payload): array
{
    // inet_ntop() is the dearest call here and a worker sees the same few
    // addresses again and again, so their text forms are kept.
    static $addresses = [];
    $length = strlen($payload);
    // kind, id, HTTP version, scheme and the peer's address family.
    if ($length < 12) {
        throw new RuntimeException('truncated payload at 0');
    }
    $kind = ord($payload[0]);
    if ($kind !== HAMSTER_REQUEST) {
        throw new RuntimeException("expected request frame, received {$kind}");
    }
    $id = unpack('J', $payload, 1)[1];
    $httpVersionCode = ord($payload[9]);
    $httpVersion = match ($httpVersionCode) {
        1 => 'HTTP/1.0',
        2 => 'HTTP/1.1',
        3 => 'HTTP/2.0',
        4 => 'HTTP/3.0',
        default => throw new RuntimeException("unsupported HTTP version {$httpVersionCode}"),
    };
    // The scheme of the client's connection, established by the Hamster
    // listener that accepted it. Never inferred from a forwarding header.
    $schemeCode = ord($payload[10]);
    $scheme = match ($schemeCode) {
        1 => 'http',
        2 => 'https',
        default => throw new RuntimeException("unsupported scheme {$schemeCode}"),
    };
    $offset = 11;
    $endpoints = [];
    for ($side = 0; $side < 2; $side++) {
        if ($offset >= $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $family = ord($payload[$offset]);
        $size = match ($family) {
            4 => 4,
            6 => 16,
            default => throw new RuntimeException("unsupported address family {$family}"),
        };
        if ($offset + 1 + $size + 2 > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $packed = substr($payload, $offset + 1, $size);
        $address = $addresses[$packed] ?? null;
        if ($address === null) {
            $address = inet_ntop($packed);
            if ($address === false) {
                throw new RuntimeException("invalid address bytes for family {$family}");
            }
            if (count($addresses) >= 256) {
                $addresses = [];
            }
            $addresses[$packed] = $address;
        }
        $offset += 1 + $size;
        $endpoints[] = $address;
        $endpoints[] = (ord($payload[$offset]) << 8) | ord($payload[$offset + 1]);
        $offset += 2;
    }
    // method (u16 length), then uri, path and query (u32 lengths).
    $fields = [];
    for ($field = 0; $field < 4; $field++) {
        $wide = $field !== 0;
        $prefix = $wide ? 4 : 2;
        if ($offset + $prefix > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $size = unpack($wide ? 'N' : 'n', $payload, $offset)[1];
        $offset += $prefix;
        if ($offset + $size > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $fields[] = substr($payload, $offset, $size);
        $offset += $size;
    }
    if ($offset + 2 > $length) {
        throw new RuntimeException("truncated payload at {$offset}");
    }
    $headerCount = (ord($payload[$offset]) << 8) | ord($payload[$offset + 1]);
    $offset += 2;
    if ($headerCount > HAMSTER_MAX_HEADERS) {
        throw new RuntimeException("too many headers: {$headerCount}");
    }
    $headers = [];
    for ($index = 0; $index < $headerCount; $index++) {
        if ($offset + 2 > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $size = (ord($payload[$offset]) << 8) | ord($payload[$offset + 1]);
        $offset += 2;
        if ($offset + $size + 4 > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $name = substr($payload, $offset, $size);
        $offset += $size;
        $size = unpack('N', $payload, $offset)[1];
        $offset += 4;
        if ($offset + $size > $length) {
            throw new RuntimeException("truncated payload at {$offset}");
        }
        $headers[] = [$name, substr($payload, $offset, $size)];
        $offset += $size;
    }
    if ($offset + 4 > $length) {
        throw new RuntimeException("truncated payload at {$offset}");
    }
    $size = unpack('N', $payload, $offset)[1];
    $offset += 4;
    if ($offset + $size !== $length) {
        throw new RuntimeException($offset + $size > $length ? "truncated payload at {$offset}" : 'request has trailing bytes');
    }
    return [
        'id' => $id,
        'http_version' => $httpVersion,
        'scheme' => $scheme,
        'peer_addr' => $endpoints[0],
        'peer_port' => $endpoints[1],
        'local_addr' => $endpoints[2],
        'local_port' => $endpoints[3],
        'method' => $fields[0],
        'uri' => $fields[1],
        'path' => $fields[2],
        'query' => $fields[3],
        'headers' => $headers,
        'body' => substr($payload, $offset, $size),
    ];
}

/** @return array{address:string,port:int} */
function hamster_decode_endpoint(string $payload, int &$offset): array
{
    $family = hamster_u8($payload, $offset);
    $packed = match ($family) {
        4 => hamster_take($payload, $offset, 4),
        6 => hamster_take($payload, $offset, 16),
        default => throw new RuntimeException("unsupported address family {$family}"),
    };
    $address = inet_ntop($packed);
    if ($address === false) {
        throw new RuntimeException("invalid address bytes for family {$family}");
    }
    return ['address' => $address, 'port' => hamster_u16($payload, $offset)];
}

function hamster_pack_u16(int $value): string
{
    return pack('n', $value);
}

function hamster_pack_u32(int $value): string
{
    return pack('N', $value);
}

function hamster_pack_u64(int $value): string
{
    return pack('N2', ($value >> 32) & 0xffffffff, $value & 0xffffffff);
}

function hamster_pack_bytes_u16(string $value): string
{
    if (strlen($value) > 0xffff) {
        throw new RuntimeException('u16 string too large');
    }
    return hamster_pack_u16(strlen($value)) . $value;
}

function hamster_pack_bytes_u32(string $value): string
{
    return hamster_pack_u32(strlen($value)) . $value;
}

function hamster_encode_response(array $response): string
{
    $head = hamster_encode_response_head($response);
    $body = $response['body'] ?? '';
    // One interpolation sizes the result once, so a large body is copied once.
    return "{$head}{$body}";
}

/**
 * hamster_encode_response(), except that a response too large for one frame
 * comes back as a HamsterLargeResponse that shares the caller's body string
 * instead of a copy of it. Pass the result to hamster_write_frame().
 */
function hamster_encode_response_frame(array $response): string|HamsterLargeResponse
{
    $head = hamster_encode_response_head($response);
    $body = $response['body'] ?? '';
    $fits = strlen($head) + strlen($body) <= HAMSTER_MAX_FRAME;
    $shareable = strlen($body) >= HAMSTER_SHARED_BODY_MIN && strlen($body) <= HAMSTER_SHARED_BODY_MAX;
    if ($fits && (! $shareable || hamster_shared_body_file() === null)) {
        return "{$head}{$body}";
    }
    // Kept apart: hamster_write_frame() sends it through the shared body
    // file, or as one frame, or in parts.
    return new HamsterLargeResponse($head, $body);
}

/** The RESPONSE payload up to and including the body's length field. */
function hamster_encode_response_head(array $response): string
{
    $headers = $response['headers'] ?? [];
    $count = count($headers);
    if ($count > HAMSTER_MAX_HEADERS) {
        throw new RuntimeException('too many response headers');
    }
    // One pack() per header instead of the field helpers, for the same reason
    // as the decoder.
    $payload = pack('CJnn', HAMSTER_RESPONSE, $response['id'], $response['status'], $count);
    foreach ($headers as [$name, $value]) {
        if (strlen($name) > 0xffff) {
            throw new RuntimeException('u16 string too large');
        }
        $payload .= pack('n', strlen($name)) . $name . pack('N', strlen($value)) . $value;
    }
    return $payload . pack('N', strlen($response['body'] ?? ''));
}

/**
 * Starts a streamed response for request $id: the head, and $first as the
 * first bytes of the body, go to the client at once. Follow it with
 * hamster_stream_write() for each piece and hamster_stream_end() once done.
 * The server sends the body chunked (HTTP/1.1) or as DATA frames, so
 * Content-Length and Transfer-Encoding are not allowed in $headers.
 */
function hamster_stream_start($stdout, int $id, int $status, array $headers, string $first = ''): void
{
    $state = hamster_stream_state();
    $state->cancelled = false;
    $state->checkedAt = 0;
    $inline = strlen($first) <= HAMSTER_STREAM_CHUNK_BYTES - 4096 ? $first : '';
    $head = hamster_encode_response_head([
        'id' => $id,
        'status' => $status,
        'headers' => $headers,
        'body' => $inline,
    ]);
    $head[0] = chr(HAMSTER_STREAM_HEAD);
    if (strlen($head) + strlen($inline) > HAMSTER_MAX_FRAME) {
        throw new RuntimeException('stream head too large');
    }
    hamster_write_frame($stdout, "{$head}{$inline}");
    if ($inline === '' && $first !== '') {
        hamster_stream_send($stdout, $id, $first);
    }
}

/**
 * Sends $data as the next piece of request $id's streamed body and returns
 * whether the client is still there. After false the rest is dropped by the
 * server, so a long stream (SSE) can stop: call hamster_stream_end() next.
 * $stdin is the worker's request stream, read only for a CANCEL (null: not
 * looked for). On Windows
 * pipes cannot be polled, so there it always returns true and the server
 * drops what the worker writes after the client left.
 */
function hamster_stream_write($stdin, $stdout, int $id, string $data): bool
{
    if (hamster_stream_cancelled($stdin, $id)) {
        return false;
    }
    hamster_stream_send($stdout, $id, $data);
    return true;
}

/** PROTOTYPE: the client's connection, borrowed for one response. */
final class HamsterDirect
{
    public static ?object $ffi = null;
    public static bool $tried = false;
    public static int $fd = -1;
    public static bool $refused = false;
    public static int $bytes = 0;
    public static bool $gone = false;
    public static string $held = '';

    public static function borrow($stdout, int $id): bool
    {
        if (self::$fd >= 0) {
            return true;
        }
        if (self::$refused) {
            return false;
        }
        if (! self::$tried) {
            self::$tried = true;
            if (getenv('HAMSTER_DIRECT') === '1' && extension_loaded('ffi') && getenv('HAMSTER_BULK_FD') !== false) {
                self::$ffi = FFI::cdef('
                    struct iov { void *base; size_t len; };
                    struct msg { void *name; unsigned int namelen; struct iov *iov; size_t iovlen; void *control; size_t controllen; int flags; };
                    struct ctl { size_t len; int level; int type; int fd; int pad; };
                    struct pfd { int fd; short events; short revents; };
                    long recvmsg(int fd, struct msg *m, int flags);
                    long send(int fd, const char *b, size_t n, int flags);
                    int poll(struct pfd *p, unsigned long n, int timeout);
                    int close(int fd); int *__errno_location(void);');
            }
        }
        if (self::$ffi === null) {
            return false;
        }
        hamster_write_all($stdout, pack('N', 9) . chr(20) . hamster_pack_u64($id));
        $f = self::$ffi;
        $byte = $f->new('char[1]');
        $iov = $f->new('struct iov');
        $iov->base = FFI::addr($byte);
        $iov->len = 1;
        $ctl = $f->new('struct ctl');
        $msg = $f->new('struct msg');
        $msg->iov = FFI::addr($iov);
        $msg->iovlen = 1;
        $msg->control = FFI::addr($ctl);
        $msg->controllen = 24;
        $bulk = (int) getenv('HAMSTER_BULK_FD');
        while ($f->recvmsg($bulk, FFI::addr($msg), 0x40000000) !== 1) {
            self::wait($bulk, 1);
        }
        if (ord($byte[0]) !== 1) {
            self::$refused = true;
            return false;
        }
        self::$fd = $ctl->fd;
        return true;
    }

    private static function wait(int $fd, int $events): void
    {
        $p = self::$ffi->new('struct pfd');
        $p->fd = $fd;
        $p->events = $events;
        self::$ffi->poll(FFI::addr($p), 1, 30000);
    }

    public static function chunk(string $data): void
    {
        self::$bytes += strlen($data);
        $framed = (self::$bytes === strlen($data) ? '' : "\r\n") . dechex(strlen($data)) . "\r\n" . $data;
        // Measurement only: holding pieces back breaks streaming.
        self::$held .= $framed;
        if (strlen(self::$held) >= (int) getenv('HAMSTER_DIRECT_HOLD')) {
            self::send(self::$held, 0);
            self::$held = '';
        }
    }

    private static function send(string $data, int $flags): void
    {
        $f = self::$ffi;
        while ($data !== '' && ! self::$gone) {
            $n = $f->send(self::$fd, $data, strlen($data), $flags | 0x4040);
            if ($n === strlen($data)) {
                return;
            }
            if ($n > 0) {
                $data = substr($data, $n);
            } elseif ($f->__errno_location()[0] === 11) {
                self::wait(self::$fd, 4);
            } else {
                self::$gone = true;
            }
        }
    }

    public static function finish($stdout, int $id): void
    {
        if (self::$fd >= 0) {
            if (self::$bytes > 0) {
                self::send(self::$held . "\r\n", 0);
                self::$held = '';
            }
            self::$ffi->close(self::$fd);
            self::$fd = -1;
            hamster_write_all($stdout, pack('N', 17) . chr(21) . hamster_pack_u64($id) . hamster_pack_u64(self::$bytes));
        }
        self::$bytes = 0;
        self::$refused = false;
        self::$gone = false;
    }
}

/** Writes $data as STREAM_CHUNK frames, without copying a piece that fits one. */
function hamster_stream_send($stdout, int $id, string $data): void
{
    if ($data !== '' && (HamsterDirect::$fd >= 0 || strlen($data) >= 32768) && HamsterDirect::borrow($stdout, $id)) {
        HamsterDirect::chunk($data);
        return;
    }
    $length = strlen($data);
    for ($offset = 0; $offset < $length; $offset += HAMSTER_STREAM_CHUNK_BYTES) {
        $size = min(HAMSTER_STREAM_CHUNK_BYTES, $length - $offset);
        $piece = $size === $length ? $data : substr($data, $offset, $size);
        if ($size >= HAMSTER_SPLIT_WRITE_BYTES && hamster_ring_send($stdout, $id, $piece)) {
            continue;
        }
        $header = chr(HAMSTER_STREAM_CHUNK) . hamster_pack_u64($id);
        if ($size < HAMSTER_SPLIT_WRITE_BYTES) {
            hamster_write_all($stdout, pack('N', $size + 9) . $header . $piece);
            continue;
        }
        hamster_write_split($stdout, $size + 9, $header, $piece);
    }
}

/**
 * The worker's stream ring, opened once: its file, data size, the next
 * position and the server's last released position.
 */
function hamster_ring(): ?stdClass
{
    static $ring = false;
    if ($ring === false) {
        $ring = null;
        $fd = getenv('HAMSTER_RING_FD');
        $size = getenv('HAMSTER_RING_BYTES');
        if (is_string($fd) && ctype_digit($fd) && is_string($size) && ctype_digit($size)) {
            $file = @fopen("php://fd/{$fd}", 'r+b');
            if ($file !== false) {
                stream_set_read_buffer($file, 0);
                stream_set_write_buffer($file, 0);
                $ring = (object) ['file' => $file, 'size' => (int) $size, 'next' => 0, 'released' => 0,
                    'map' => hamster_ring_map((int) $fd, (int) $size)];
            }
        }
    }
    return $ring;
}

/**
 * Maps the stream ring into this process with FFI, where FFI is loaded and
 * allowed (the CLI allows it under the default ffi.enable=preload), so a chunk
 * is copied straight into the memory the server reads instead of through
 * write(2), which locks and unlocks every 4 KiB page of it. Null without FFI,
 * or with HAMSTER_RING_FFI=0: the ring is then written through its file.
 */
function hamster_ring_map(int $fd, int $size): ?stdClass
{
    if (getenv('HAMSTER_RING_FFI') === '0' || ! extension_loaded('ffi')) {
        return null;
    }
    try {
        $ffi = FFI::cdef('void *mmap(void *addr, size_t length, int prot, int flags, int fd, long offset);');
        // PROT_READ | PROT_WRITE, MAP_SHARED.
        $address = $ffi->mmap(null, HAMSTER_RING_HEADER + $size, 3, 1, $fd, 0);
        if ($address === null || $ffi->cast('intptr_t', $address)->cdata === -1) {
            return null;
        }
        return (object) [
            'ffi' => $ffi,
            'bytes' => $ffi->cast('unsigned char *', $address),
            'released' => $ffi->cast('uint64_t *', $address),
        ];
    } catch (Throwable) {
        return null;
    }
}

/**
 * Writes $data to the stream ring and announces it as a STREAM_CHUNK_SHARED,
 * when the ring has room for it past what the server still holds. False
 * when it has none, or there is no ring: send it in frames then.
 */
function hamster_ring_send($stdout, int $id, string $data): bool
{
    $ring = hamster_ring();
    $length = strlen($data);
    if ($ring === null || $length > $ring->size) {
        return false;
    }
    $position = $ring->next;
    if ($position % $ring->size + $length > $ring->size) {
        // A chunk never wraps: it starts at the next turn.
        $position = intdiv($position + $ring->size - 1, $ring->size) * $ring->size;
    }
    $end = $position + $length;
    if ($end - $ring->released > $ring->size) {
        // Ask the server how far it has got before giving up on the ring.
        if ($ring->map !== null) {
            // One aligned 8-byte load of the value the server stores whole.
            $ring->released = $ring->map->released[0];
        } else {
            fseek($ring->file, 0);
            $header = fread($ring->file, 8);
            if (! is_string($header) || strlen($header) !== 8) {
                return false;
            }
            $ring->released = unpack('P', $header)[1];
        }
        if ($end - $ring->released > $ring->size) {
            return false;
        }
    }
    $offset = HAMSTER_RING_HEADER + $position % $ring->size;
    if ($ring->map !== null) {
        FFI::memcpy(FFI::addr($ring->map->bytes[$offset]), $data, $length);
    } else {
        fseek($ring->file, $offset);
        hamster_write_all($ring->file, $data);
    }
    $ring->next = $end;
    hamster_write_all(
        $stdout,
        pack('N', 21) . chr(HAMSTER_STREAM_CHUNK_SHARED) . hamster_pack_u64($id)
            . hamster_pack_u64($position) . pack('N', $length)
    );
    return true;
}

/** Ends request $id's streamed body. Send it once the request is cleaned up. */
function hamster_stream_end($stdout, int $id): void
{
    HamsterDirect::finish($stdout, $id);
    hamster_write_frame($stdout, chr(HAMSTER_STREAM_END) . hamster_pack_u64($id));
}

/** Whether the server has said that request $id's client has gone. */
function hamster_stream_cancelled($stdin, int $id): bool
{
    $state = hamster_stream_state();
    if ($state->cancelled || $stdin === null || PHP_OS_FAMILY === 'Windows') {
        return $state->cancelled;
    }
    // Look at most every HAMSTER_CANCEL_CHECK_NS: a burst of small events
    // then costs one poll, not one per event.
    $now = hrtime(true);
    if ($now - $state->checkedAt < HAMSTER_CANCEL_CHECK_NS) {
        return false;
    }
    $state->checkedAt = $now;
    // The server writes nothing else while a stream is open, so anything
    // readable is a CANCEL. stream_select() counts data already in PHP's
    // read buffer too.
    $read = [$stdin];
    $write = null;
    $except = null;
    while (@stream_select($read, $write, $except, 0) > 0) {
        $frame = hamster_read_one_frame($stdin);
        if ($frame === null) {
            throw new RuntimeException('the server closed stdin during a stream');
        }
        if (hamster_check_cancel($frame) === $id) {
            $state->cancelled = true;
            break;
        }
        $read = [$stdin];
    }
    return $state->cancelled;
}

/** Validates a CANCEL frame and returns the request ID it names. */
function hamster_check_cancel(string $frame): int
{
    if (strlen($frame) !== 9 || ord($frame[0]) !== HAMSTER_CANCEL) {
        throw new RuntimeException('expected a CANCEL frame during a stream, received kind ' . ord($frame[0]));
    }
    $offset = 1;
    return hamster_u64($frame, $offset);
}

function hamster_stream_state(): object
{
    static $state = null;
    return $state ??= new class {
        public bool $cancelled = false;
        public int $checkedAt = 0;
    };
}

/**
 * Sends $response with its body through the shared body file, when the
 * server gave one and the body is between HAMSTER_SHARED_BODY_MIN and
 * HAMSTER_SHARED_BODY_MAX; returns false, having sent nothing, otherwise. The body is written
 * into pages the file already holds, a memory copy, where a pipe or socket
 * allocates kernel buffers for every write.
 */
function hamster_write_shared($stream, HamsterLargeResponse $response): bool
{
    $length = strlen($response->body);
    if ($length < HAMSTER_SHARED_BODY_MIN || $length > HAMSTER_SHARED_BODY_MAX) {
        return false;
    }
    $kind = match (ord($response->head[0])) {
        HAMSTER_RESPONSE => HAMSTER_RESPONSE_SHARED,
        HAMSTER_RESPONSE_BEFORE_CLEANUP => HAMSTER_RESPONSE_SHARED_BEFORE_CLEANUP,
        default => null,
    };
    $file = $kind === null ? null : hamster_shared_body_file();
    if ($file === null) {
        return false;
    }
    if (fseek($file, 0) !== 0) {
        throw new RuntimeException('cannot seek the shared body file');
    }
    $written = fwrite($file, $response->body);
    $offset = 0;
    while (true) {
        if ($written === false || $written === 0) {
            throw new RuntimeException('shared body write failed');
        }
        $offset += $written;
        if ($offset >= $length) {
            break;
        }
        $written = fwrite($file, substr($response->body, $offset));
    }
    $head = $response->head;
    $head[0] = chr($kind);
    hamster_write_frame($stream, $head);
    return true;
}

/** @return resource|null The shared body file, opened once. */
function hamster_shared_body_file()
{
    static $file = false;
    if ($file === false) {
        $file = null;
        $fd = getenv('HAMSTER_BODY_FD');
        if (is_string($fd) && ctype_digit($fd)) {
            $opened = @fopen("php://fd/{$fd}", 'r+b');
            $file = $opened === false ? null : $opened;
        }
    }
    return $file;
}

function hamster_respond_before_cleanup(): bool
{
    return getenv('HAMSTER_RESPOND_BEFORE_CLEANUP') === '1';
}

/** Turns an encoded RESPONSE into a RESPONSE_BEFORE_CLEANUP with the same fields. */
function hamster_before_cleanup(string|HamsterLargeResponse $responsePayload): string|HamsterLargeResponse
{
    if ($responsePayload instanceof HamsterLargeResponse) {
        $responsePayload = clone $responsePayload;
    }
    hamster_before_cleanup_in_place($responsePayload);
    return $responsePayload;
}

/**
 * hamster_before_cleanup() for a frame the caller no longer needs as a
 * RESPONSE: changes the kind byte in place instead of copying the body.
 */
function hamster_before_cleanup_in_place(string|HamsterLargeResponse &$responsePayload): void
{
    if ($responsePayload instanceof HamsterLargeResponse) {
        $head = &$responsePayload->head;
    } else {
        $head = &$responsePayload;
    }
    if ($head === '' || ord($head[0]) !== HAMSTER_RESPONSE) {
        throw new RuntimeException('only a RESPONSE frame can be sent before cleanup');
    }
    $head[0] = chr(HAMSTER_RESPONSE_BEFORE_CLEANUP);
}

function hamster_send_cleanup_done($stdout, int $id): void
{
    hamster_write_frame($stdout, chr(HAMSTER_CLEANUP_DONE) . hamster_pack_u64($id));
}

function hamster_send_ready($stdout): void
{
    hamster_write_frame(
        $stdout,
        chr(HAMSTER_READY) . hamster_pack_u16(HAMSTER_PROTOCOL_VERSION) . hamster_pack_u32(getmypid())
    );
}

/**
 * Has a fatal error that ends this worker say so on standard error, which the
 * server logs. Call it before the application loads.
 *
 * Frameworks turn `display_errors` off and log a fatal error to a place of
 * their own, or lose it when that place is not writable, so running out of
 * `memory_limit` reached the server's log only as a closed pipe. Where PHP
 * still writes its errors to standard error itself, nothing is added.
 */
function hamster_report_fatal_errors(): void
{
    // Freed first: after memory_limit is hit there may be none left to report it.
    $reserve = str_repeat("\0", 64 * 1024);
    register_shutdown_function(static function () use (&$reserve): void {
        $reserve = null;
        $error = error_get_last();
        $fatal = E_ERROR | E_PARSE | E_CORE_ERROR | E_COMPILE_ERROR | E_USER_ERROR | E_RECOVERABLE_ERROR;
        if ($error === null || ($error['type'] & $fatal) === 0) {
            return;
        }
        $message = str_replace(["\r", "\n"], ' ', substr($error['message'], 0, 2000));
        $outOfMemory = str_starts_with($message, 'Allowed memory size');
        if (ini_get('display_errors') !== 'stderr') {
            fwrite(STDERR, "PHP fatal error: {$message} in {$error['file']}:{$error['line']}\n");
        }
        if ($outOfMemory) {
            fwrite(STDERR, 'this request needed more than memory_limit (' . ini_get('memory_limit')
                . '); raise HAMSTER_PHP_MEMORY_LIMIT, or memory_limit under [hosts.locations.php],'
                . " if that is expected (doc/PHP_SIZING.md)\n");
        }
    });
}

/** Whether the server asked this process to boot once and fork its workers. */
function hamster_prefork(): bool
{
    return getenv('HAMSTER_PREFORK') === '1';
}

/**
 * Tells the server that the application has booted and this worker is ready.
 *
 * With php.prefork the process that gets here is not a worker: it stays as
 * the pool's booted parent, forks a worker each time the server asks, and
 * returns only in a forked worker. That worker shares the parent's booted
 * application and loaded code with the other workers instead of holding its
 * own copy. Its $stdin and $stdout are replaced by its own connection to the
 * server, so a caller that kept the old stream elsewhere must take the new one.
 *
 * $afterFork runs in each forked worker before it reports READY. Use it to
 * drop anything that must not be shared between processes, such as a
 * database connection the application opened while it booted.
 *
 * @param resource $stdin
 * @param resource $stdout
 */
function hamster_ready(&$stdin, &$stdout, ?callable $afterFork = null): void
{
    if (! hamster_prefork()) {
        hamster_send_ready($stdout);
        return;
    }
    $path = hamster_serve_forks($stdin, $stdout);
    $connection = hamster_forked_worker_setup($stdin, $stdout, $path);
    $stdin = $connection;
    $stdout = $connection;
    if ($afterFork !== null) {
        $afterFork();
    }
    hamster_send_ready($stdout);
}

/**
 * The booted parent's loop. Returns the server's socket path in a forked
 * worker; the parent itself only ever exits.
 *
 * @param resource $stdin
 * @param resource $stdout
 */
function hamster_serve_forks($stdin, $stdout): string
{
    if (PHP_OS_FAMILY !== 'Linux' || ! function_exists('pcntl_fork')) {
        // Written here, not thrown: a framework's exception handler may keep
        // an exception to itself, and the server would see only a closed pipe.
        fwrite(STDERR, 'php.prefork needs Linux and the pcntl extension, which this PHP (' . PHP_BINARY
            . ') does not have; in an official PHP image add it with "docker-php-ext-install pcntl",'
            . " or leave prefork off\n");
        exit(2);
    }
    // The kernel reaps exited workers, so none stays a zombie while the
    // parent waits for the next FORK. The server watches each worker on its
    // own and does not need the parent to report exits.
    pcntl_signal(SIGCHLD, SIG_IGN);
    hamster_write_frame(
        $stdout,
        chr(HAMSTER_ZYGOTE_READY) . hamster_pack_u16(HAMSTER_PROTOCOL_VERSION) . hamster_pack_u32(getmypid())
    );
    while (($frame = hamster_read_frame($stdin)) !== null) {
        $kind = ord($frame[0]);
        if ($kind === HAMSTER_SHUTDOWN) {
            if (strlen($frame) !== 1) {
                throw new RuntimeException('shutdown frame has trailing bytes');
            }
            hamster_send_shutdown_ack($stdout);
            exit(0);
        }
        if ($kind !== HAMSTER_FORK) {
            throw new RuntimeException("prefork parent received frame kind {$kind}");
        }
        $offset = 1;
        $path = hamster_bytes_u16($frame, $offset);
        if ($offset !== strlen($frame) || $path === '') {
            throw new RuntimeException('malformed FORK frame');
        }
        $pid = pcntl_fork();
        if ($pid === 0) {
            return $path;
        }
        hamster_write_frame($stdout, chr(HAMSTER_FORKED) . hamster_pack_u32(max($pid, 0)));
    }
    exit(0);
}

/**
 * Detaches a forked worker from its parent's pipes and connects it to the
 * server.
 *
 * @param resource $stdin
 * @param resource $stdout
 * @return resource
 */
function hamster_forked_worker_setup($stdin, $stdout, string $path)
{
    pcntl_signal(SIGCHLD, SIG_DFL);
    // Holding the parent's pipes would keep the server from seeing the
    // parent exit. Descriptors 0 and 1 are reopened on /dev/null so that
    // nothing the application prints can reach a pipe; the statics keep
    // them open for the rest of the process.
    static $sinks = [];
    foreach ([$stdin, $stdout] as $stream) {
        if (is_resource($stream)) {
            fclose($stream);
        }
    }
    if (defined('STDIN') && is_resource(STDIN)) {
        fclose(STDIN);
        $sinks[] = fopen('/dev/null', 'rb');
    }
    if (defined('STDOUT') && is_resource(STDOUT)) {
        fclose(STDOUT);
        $sinks[] = fopen('/dev/null', 'wb');
    }
    // A worker must not repeat its parent's (and its siblings')
    // mt_rand()/rand()/shuffle() sequence.
    mt_srand();

    $connection = @stream_socket_client('unix://' . $path, $errorCode, $errorMessage, 10);
    if ($connection === false) {
        throw new RuntimeException("forked worker cannot connect to the server: {$errorMessage}");
    }
    stream_set_blocking($connection, true);
    stream_set_timeout($connection, 365 * 24 * 3600);
    stream_set_write_buffer($connection, 0);
    return $connection;
}

function hamster_send_shutdown_ack($stdout): void
{
    hamster_write_frame($stdout, chr(HAMSTER_SHUTDOWN_ACK));
}
