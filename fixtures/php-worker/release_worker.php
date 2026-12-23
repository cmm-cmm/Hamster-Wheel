<?php

declare(strict_types=1);

/**
 * Test-only worker for reload and sizing tests. It loads HAMSTER_TEST_RELEASE
 * once while it boots, as a framework loads an application, and answers every
 * request with what that file returned, its PID and its memory_limit, or on
 * /opcache with how OPcache runs in it.
 */

require __DIR__ . '/protocol.php';
hamster_report_fatal_errors();

$stdin = hamster_open_worker_stdin();
$stdout = fopen('php://stdout', 'wb');
$release = require getenv('HAMSTER_TEST_RELEASE');
hamster_ready($stdin, $stdout);

while (($frame = hamster_read_frame($stdin)) !== null) {
    if (ord($frame[0]) === HAMSTER_SHUTDOWN) {
        hamster_send_shutdown_ack($stdout);
        exit(0);
    }
    $request = hamster_decode_request($frame);
    if ($request['path'] === '/exhaust') {
        // Frameworks do this; the report must not depend on PHP's own.
        ini_set('display_errors', '0');
        $data = str_repeat('x', 4 * 1024 * 1024 * 1024);
    }
    $body = $release . ' ' . getmypid() . ' ' . ini_get('memory_limit');
    if ($request['path'] === '/opcache') {
        $status = function_exists('opcache_get_status') ? opcache_get_status(false) : false;
        $body = match (true) {
            ! is_array($status) || ! $status['opcache_enabled'] => 'off',
            $status['jit']['on'] => 'jit ' . ini_get('opcache.jit'),
            default => 'on',
        };
    }
    hamster_write_frame($stdout, hamster_encode_response([
        'id' => $request['id'],
        'status' => 200,
        'headers' => [['Content-Type', 'text/plain']],
        'body' => $body,
    ]));
}
