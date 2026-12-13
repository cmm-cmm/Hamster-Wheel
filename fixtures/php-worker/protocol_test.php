<?php

declare(strict_types=1);

require __DIR__ . '/protocol.php';

$checks = 0;
$failures = 0;

function check_protocol(string $what, mixed $actual, mixed $expected): void
{
    global $checks, $failures;
    $checks++;
    if ($actual !== $expected) {
        $failures++;
        fwrite(STDERR, sprintf(
            "FAIL %s\n  expected: %s\n  actual:   %s\n",
            $what,
            var_export($expected, true),
            var_export($actual, true)
        ));
    }
}

function endpoint(int $family, string $address, int $port): string
{
    $packed = inet_pton($address);
    if ($packed === false) {
        throw new RuntimeException("cannot pack {$address}");
    }

    return chr($family) . $packed . hamster_pack_u16($port);
}

function request_payload(int $httpVersion = 1, int $peerFamily = 4, int $scheme = 1): string
{
    return chr(HAMSTER_REQUEST)
        . hamster_pack_u64(7)
        . chr($httpVersion)
        . chr($scheme)
        . endpoint($peerFamily, $peerFamily === 4 ? '127.0.0.2' : '2001:db8::2', 43210)
        . endpoint(6, '2001:db8::1', 8080)
        . hamster_pack_bytes_u16('POST')
        . hamster_pack_bytes_u32('/submit?q=1')
        . hamster_pack_bytes_u32('/submit')
        . hamster_pack_bytes_u32('q=1')
        . hamster_pack_u16(2)
        . hamster_pack_bytes_u16('host') . hamster_pack_bytes_u32('example.test:8080')
        . hamster_pack_bytes_u16('x-binary') . hamster_pack_bytes_u32("a\0b")
        . hamster_pack_bytes_u32("body\0bytes");
}

$decoded = hamster_decode_request(request_payload());
check_protocol('request ID', $decoded['id'], 7);
check_protocol('HTTP/1.0 enum', $decoded['http_version'], 'HTTP/1.0');
check_protocol('http scheme enum', $decoded['scheme'], 'http');
check_protocol('IPv4 peer', $decoded['peer_addr'], '127.0.0.2');
check_protocol('peer port', $decoded['peer_port'], 43210);
check_protocol('IPv6 local address', $decoded['local_addr'], '2001:db8::1');
check_protocol('local port', $decoded['local_port'], 8080);
check_protocol('binary header', $decoded['headers'][1][1], "a\0b");
check_protocol('binary body', $decoded['body'], "body\0bytes");

$decodedV6 = hamster_decode_request(request_payload(2, 6));
check_protocol('HTTP/1.1 enum', $decodedV6['http_version'], 'HTTP/1.1');
check_protocol('IPv6 peer', $decodedV6['peer_addr'], '2001:db8::2');
check_protocol('HTTP/2 enum', hamster_decode_request(request_payload(3))['http_version'], 'HTTP/2.0');
check_protocol('https scheme enum', hamster_decode_request(request_payload(2, 4, 2))['scheme'], 'https');

foreach ([
    'unsupported HTTP version' => request_payload(4),
    'unsupported address family' => request_payload(1, 5),
    'unsupported scheme' => request_payload(1, 4, 3),
    'zero scheme' => request_payload(1, 4, 0),
    'truncated metadata' => substr(request_payload(), 0, 13),
    'trailing metadata' => request_payload() . "\0",
] as $what => $payload) {
    $rejected = false;
    try {
        hamster_decode_request($payload);
    } catch (RuntimeException) {
        $rejected = true;
    }
    check_protocol("{$what} fails closed", $rejected, true);
}

// A response larger than one frame goes as PART frames whose slices join
// back into the RESPONSE payload; only when the server announced a limit.
putenv('HAMSTER_MAX_RESPONSE_SIZE');
check_protocol('no announced limit means one frame', hamster_max_response_size(), HAMSTER_MAX_FRAME);
putenv('HAMSTER_MAX_RESPONSE_SIZE=' . (3 * HAMSTER_MAX_FRAME));
$big = hamster_encode_response([
    'id' => 9,
    'status' => 200,
    'headers' => [['Content-Type', 'text/html']],
    'body' => str_repeat('r', 2 * HAMSTER_MAX_FRAME + 5),
]);
$out = fopen('php://memory', 'w+b');
hamster_write_frame($out, $big);
rewind($out);
$joined = '';
$kinds = [];
while (($prefix = fread($out, 4)) !== '' && $prefix !== false) {
    $length = unpack('Nlength', $prefix)['length'];
    $frame = '';
    while (strlen($frame) < $length) {
        $frame .= fread($out, $length - strlen($frame));
    }
    check_protocol('a part fits one frame', $length <= HAMSTER_MAX_FRAME, true);
    $kinds[] = ord($frame[0]);
    $joined .= substr($frame, 1);
}
check_protocol('parts end with LAST_PART', $kinds, [HAMSTER_PART, HAMSTER_PART, HAMSTER_LAST_PART]);
check_protocol('parts join into the RESPONSE payload', $joined === $big, true);
$refused = false;
try {
    hamster_write_frame(fopen('php://memory', 'w+b'), $big . str_repeat('x', HAMSTER_MAX_FRAME));
} catch (RuntimeException) {
    $refused = true;
}
check_protocol('a response over the announced limit is refused', $refused, true);
// The same response kept as head and body writes the same bytes, without a
// frame string that copies the body.
unset($joined, $out);
putenv('HAMSTER_MAX_RESPONSE_SIZE=' . (3 * HAMSTER_MAX_FRAME));
$fields = [
    'id' => 9,
    'status' => 200,
    'headers' => [['Content-Type', 'text/html']],
    'body' => str_repeat('r', 2 * HAMSTER_MAX_FRAME + 5),
];
$lazy = hamster_encode_response_frame($fields);
check_protocol('a large response is kept as head and body', $lazy instanceof HamsterLargeResponse, true);
check_protocol('its length is the encoded length', $lazy->length(), strlen($big));
check_protocol('a slice across head and body matches', $lazy->slice(20, 40), substr($big, 20, 40));
$fromString = fopen('php://memory', 'w+b');
hamster_write_frame($fromString, $big);
$fromParts = fopen('php://memory', 'w+b');
hamster_write_frame($fromParts, $lazy);
$digest = static function ($stream): string {
    rewind($stream);
    $context = hash_init('sha256');
    hash_update_stream($context, $stream);
    return hash_final($context);
};
check_protocol(
    'head and body write the same parts as the encoded string',
    $digest($fromParts),
    $digest($fromString)
);
fclose($fromString);
fclose($fromParts);
$early = hamster_before_cleanup($lazy);
check_protocol(
    'before cleanup changes only the copy of the head',
    [ord($early->head[0]), ord($lazy->head[0])],
    [HAMSTER_RESPONSE_BEFORE_CLEANUP, HAMSTER_RESPONSE]
);
hamster_before_cleanup_in_place($lazy);
check_protocol('before cleanup in place changes the head', ord($lazy->head[0]), HAMSTER_RESPONSE_BEFORE_CLEANUP);
check_protocol(
    'a small response stays one string',
    hamster_encode_response_frame(['id' => 1, 'status' => 204]),
    hamster_encode_response(['id' => 1, 'status' => 204])
);
putenv('HAMSTER_MAX_RESPONSE_SIZE');

if ($failures !== 0) {
    fwrite(STDERR, "{$failures} of {$checks} checks failed\n");
    exit(1);
}
fwrite(STDOUT, "{$checks} checks passed\n");
