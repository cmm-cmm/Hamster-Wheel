<?php

// What fixtures/php-worker/protocol.php costs a worker per request, without
// the server: decoding one REQUEST frame like the one a /hello from oha
// produces, and encoding a small RESPONSE. Prints nanoseconds per call.
//
//   php benchmarks/php_protocol_cost.php [ITERATIONS]
//
// Run it with the PHP the workers use (php/8.5/php); compare two versions of
// protocol.php by running each checkout's copy.

declare(strict_types=1);

require __DIR__ . '/../fixtures/php-worker/protocol.php';

$iterations = (int) ($argv[1] ?? 200000);

$frame = chr(HAMSTER_REQUEST) . hamster_pack_u64(7) . chr(2) . chr(1)
    . chr(4) . inet_pton('127.0.0.1') . hamster_pack_u16(50000)
    . chr(4) . inet_pton('127.0.0.1') . hamster_pack_u16(8080)
    . hamster_pack_bytes_u16('GET')
    . hamster_pack_bytes_u32('/hello')
    . hamster_pack_bytes_u32('/hello')
    . hamster_pack_bytes_u32('')
    . hamster_pack_u16(3)
    . hamster_pack_bytes_u16('host') . hamster_pack_bytes_u32('127.0.0.1:8080')
    . hamster_pack_bytes_u16('user-agent') . hamster_pack_bytes_u32('oha/1.4.5')
    . hamster_pack_bytes_u16('accept') . hamster_pack_bytes_u32('*/*')
    . hamster_pack_bytes_u32('');

$start = hrtime(true);
for ($index = 0; $index < $iterations; $index++) {
    $request = hamster_decode_request($frame);
}
$decode = (hrtime(true) - $start) / $iterations;

$start = hrtime(true);
for ($index = 0; $index < $iterations; $index++) {
    $payload = hamster_encode_response([
        'id' => $request['id'],
        'status' => 200,
        'headers' => [['content-type', 'text/plain; charset=utf-8']],
        'body' => 'Hello from PHP',
    ]);
}
$encode = (hrtime(true) - $start) / $iterations;

printf("PHP %s, %d iterations\n", PHP_VERSION, $iterations);
printf("decode request  %5.0f ns\n", $decode);
printf("encode response %5.0f ns\n", $encode);
