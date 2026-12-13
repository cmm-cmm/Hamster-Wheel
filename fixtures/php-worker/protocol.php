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
    $result = '';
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
    $offset = 0;
    while ($offset < strlen($bytes)) {
        $written = fwrite($stream, substr($bytes, $offset));
        if ($written === false || $written === 0) {
            throw new RuntimeException('stdout write failed');
        }
        $offset += $written;
    }
    fflush($stream);
}

function hamster_read_frame($stream): ?string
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
    hamster_write_all($stream, pack('N', $length));
    hamster_write_all($stream, $payload);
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
        hamster_write_all($stream, pack('N', $size + 1) . chr($kind));
        hamster_write_all(
            $stream,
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

/** Frames this large are written as prefix and payload, without a copy. */
const HAMSTER_SPLIT_WRITE_BYTES = 32 * 1024;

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

function hamster_decode_request(string $payload): array
{
    $offset = 0;
    $kind = ord(hamster_take($payload, $offset, 1));
    if ($kind !== HAMSTER_REQUEST) {
        throw new RuntimeException("expected request frame, received {$kind}");
    }
    $id = hamster_u64($payload, $offset);
    $httpVersionCode = hamster_u8($payload, $offset);
    $httpVersion = match ($httpVersionCode) {
        1 => 'HTTP/1.0',
        2 => 'HTTP/1.1',
        3 => 'HTTP/2.0',
        default => throw new RuntimeException("unsupported HTTP version {$httpVersionCode}"),
    };
    // The scheme of the client's connection, established by the Hamster
    // listener that accepted it. Never inferred from a forwarding header.
    $schemeCode = hamster_u8($payload, $offset);
    $scheme = match ($schemeCode) {
        1 => 'http',
        2 => 'https',
        default => throw new RuntimeException("unsupported scheme {$schemeCode}"),
    };
    $peer = hamster_decode_endpoint($payload, $offset);
    $local = hamster_decode_endpoint($payload, $offset);
    $request = [
        'id' => $id,
        'http_version' => $httpVersion,
        'scheme' => $scheme,
        'peer_addr' => $peer['address'],
        'peer_port' => $peer['port'],
        'local_addr' => $local['address'],
        'local_port' => $local['port'],
        'method' => hamster_bytes_u16($payload, $offset),
        'uri' => hamster_bytes_u32($payload, $offset),
        'path' => hamster_bytes_u32($payload, $offset),
        'query' => hamster_bytes_u32($payload, $offset),
        'headers' => [],
    ];
    $headerCount = hamster_u16($payload, $offset);
    if ($headerCount > HAMSTER_MAX_HEADERS) {
        throw new RuntimeException("too many headers: {$headerCount}");
    }
    for ($index = 0; $index < $headerCount; $index++) {
        $request['headers'][] = [
            hamster_bytes_u16($payload, $offset),
            hamster_bytes_u32($payload, $offset),
        ];
    }
    $request['body'] = hamster_bytes_u32($payload, $offset);
    if ($offset !== strlen($payload)) {
        throw new RuntimeException('request has trailing bytes');
    }
    return $request;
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
    if (strlen($head) + strlen($body) <= HAMSTER_MAX_FRAME) {
        return "{$head}{$body}";
    }
    return new HamsterLargeResponse($head, $body);
}

/** The RESPONSE payload up to and including the body's length field. */
function hamster_encode_response_head(array $response): string
{
    $headers = $response['headers'] ?? [];
    if (count($headers) > HAMSTER_MAX_HEADERS) {
        throw new RuntimeException('too many response headers');
    }
    $payload = chr(HAMSTER_RESPONSE)
        . hamster_pack_u64($response['id'])
        . hamster_pack_u16($response['status'])
        . hamster_pack_u16(count($headers));
    foreach ($headers as [$name, $value]) {
        $payload .= hamster_pack_bytes_u16($name) . hamster_pack_bytes_u32($value);
    }
    return $payload . hamster_pack_u32(strlen($response['body'] ?? ''));
}

/** Whether the server allows a response before the request's cleanup. */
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

function hamster_send_shutdown_ack($stdout): void
{
    hamster_write_frame($stdout, chr(HAMSTER_SHUTDOWN_ACK));
}
