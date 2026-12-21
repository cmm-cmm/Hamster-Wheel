<?php

declare(strict_types=1);

require __DIR__ . '/protocol.php';

/** @var FixtureApplication $application */
$application = require __DIR__ . '/bootstrap.php';
$stdin = hamster_open_worker_stdin();
$stdout = fopen('php://stdout', 'wb');
if ($stdout === false) {
    fwrite(STDERR, "cannot open standard streams\n");
    exit(2);
}

hamster_ready($stdin, $stdout);

while (($frame = hamster_read_frame($stdin)) !== null) {
    $kind = ord($frame[0]);
    if ($kind === HAMSTER_SHUTDOWN) {
        if (strlen($frame) !== 1) {
            throw new RuntimeException('shutdown frame has trailing bytes');
        }
        hamster_send_shutdown_ack($stdout);
        exit(0);
    }

    $request = hamster_decode_request($frame);
    $application->requestCount++;

    parse_str($request['query'], $query);
    if (isset($query['execution_marker'], $query['execution_id'])) {
        file_put_contents(
            (string) $query['execution_marker'],
            (string) $query['execution_id'] . "\n",
            FILE_APPEND | LOCK_EX
        );
    }

    if ($request['path'] === '/malformed') {
        hamster_write_frame($stdout, chr(99));
        continue;
    }
    if ($request['path'] === '/truncated') {
        hamster_write_all($stdout, pack('N', 32) . "short");
        exit(31);
    }

    if (isset($query['start_marker'])) {
        file_put_contents((string) $query['start_marker'], (string) getmypid(), LOCK_EX);
    }
    if ($request['path'] === '/delay' || $request['path'] === '/state-delay' || $request['path'] === '/crash') {
        $milliseconds = min(10_000, max(0, (int) ($query['ms'] ?? 0)));
        usleep($milliseconds * 1000);
    }
    if (isset($query['done_marker'])) {
        file_put_contents((string) $query['done_marker'], (string) getmypid(), LOCK_EX);
    }
    if ($request['path'] === '/crash') {
        exit(42);
    }

    // Streamed responses: ?chunks=N pieces ?ms apart (?bytes=N each, else a
    // numbered line). /sse sends them as events; /stream-exit dies after the
    // first; ?cancel_marker=FILE records where the client was found gone.
    if (str_starts_with($request['path'], '/stream') || $request['path'] === '/sse') {
        $sse = $request['path'] === '/sse';
        $chunks = min(100_000, max(0, (int) ($query['chunks'] ?? 3)));
        $pause = min(10_000, max(0, (int) ($query['ms'] ?? 0))) * 1000;
        $bytes = (int) ($query['bytes'] ?? 0);
        hamster_stream_start($stdout, $request['id'], 200, [
            ['content-type', $sse ? 'text/event-stream' : 'text/plain; charset=utf-8'],
            ['cache-control', 'no-cache'],
        ], $sse ? ": open\n\n" : '');
        // Built once, as the FrankenPHP and RoadRunner workers of the
        // benchmarks build it.
        $data = $bytes > 0 ? substr(str_repeat('0123456789abcdef', intdiv($bytes, 16) + 1), 0, $bytes) : '';
        for ($index = 0; $index < $chunks; $index++) {
            if ($index > 0 && $pause > 0) {
                usleep($pause);
            }
            $piece = match (true) {
                $bytes > 0 => $data,
                $sse => "data: event {$index}\n\n",
                default => "chunk {$index}\n",
            };
            if (!hamster_stream_write($stdin, $stdout, $request['id'], $piece)) {
                if (isset($query['cancel_marker'])) {
                    // Written aside and renamed, so a reader never sees the
                    // file before its text.
                    $marker = (string) $query['cancel_marker'];
                    file_put_contents("{$marker}.tmp", "cancelled at {$index}");
                    rename("{$marker}.tmp", $marker);
                }
                break;
            }
            if ($request['path'] === '/stream-exit') {
                exit(45);
            }
        }
        if ($request['path'] === '/stream-stall') {
            usleep(min(10_000, max(0, (int) ($query['stall_ms'] ?? 0))) * 1000);
        }
        hamster_stream_end($stdout, $request['id']);
        continue;
    }

    $response = [
        'id' => $request['id'],
        'status' => 200,
        'headers' => [['content-type', 'text/plain; charset=utf-8']],
        'body' => 'Hello from PHP',
    ];

    switch ($request['path']) {
        case '/state':
        case '/state-delay':
            $response['headers'] = [['content-type', 'application/json']];
            $response['body'] = json_encode([
                'pid' => getmypid(),
                'bootstrap' => $application->bootstrapCount,
                'request' => $application->requestCount,
                'boot_pid' => $application->bootPid,
                'parent' => function_exists('posix_getppid') ? posix_getppid() : 0,
                'random' => mt_rand(),
            ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            break;
        case '/json':
            $response['headers'] = [['content-type', 'application/json']];
            $response['body'] = json_encode(
                ['message' => 'Hello from PHP'],
                JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES
            );
            break;
        case '/inspect':
            $response['headers'] = [['content-type', 'application/json']];
            $response['body'] = json_encode([
                'method' => $request['method'],
                'uri' => $request['uri'],
                'path' => $request['path'],
                'query' => $request['query'],
                'headers' => $request['headers'],
                'body' => $request['body'],
            ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            break;
        case '/metadata':
            $response['headers'] = [['content-type', 'application/json']];
            $response['body'] = json_encode([
                'pid' => getmypid(),
                'http_version' => $request['http_version'],
                'scheme' => $request['scheme'],
                'peer_addr' => $request['peer_addr'],
                'peer_port' => $request['peer_port'],
                'local_addr' => $request['local_addr'],
                'local_port' => $request['local_port'],
                'method' => $request['method'],
                'uri' => $request['uri'],
                'headers' => $request['headers'],
            ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            break;
        case '/echo':
            $response['status'] = 201;
            $response['headers'] = [
                ['content-type', 'application/octet-stream'],
                ['x-php-worker', 'persistent'],
                ['x-repeat', 'one'],
                ['x-repeat', 'two'],
            ];
            $response['body'] = $request['body'];
            break;
        case '/large':
            $response['headers'] = [['content-type', 'application/octet-stream']];
            $response['body'] = $request['body'];
            break;
        case '/sendfile':
            $seen = '';
            foreach ($request['headers'] as [$name, $value]) {
                if (strtolower($name) === 'x-sendfile-type') {
                    $seen = $value;
                }
            }
            $response['status'] = (int) ($query['status'] ?? 200);
            $response['headers'] = [
                ['x-sendfile', (string) ($query['path'] ?? '')],
                ['content-disposition', 'attachment; filename="report.txt"'],
                ['x-sendfile-type-seen', $seen],
            ];
            $response['body'] = 'body from PHP';
            break;
        case '/page_headers':
            // The response head of a Laravel page: eight headers, two cookies.
            $response['headers'] = [
                ['content-type', 'text/html; charset=UTF-8'],
                ['cache-control', 'no-cache, private'],
                ['date', 'Mon, 14 Dec 2026 12:00:00 GMT'],
                ['x-frame-options', 'SAMEORIGIN'],
                ['x-content-type-options', 'nosniff'],
                ['vary', 'Accept-Encoding'],
                ['set-cookie', 'XSRF-TOKEN=eyJpdiI6IkJ6Y2xTd0xXRkR1d1dBTmVlWnRrWkE9PSIsInZhbHVlIjoi; expires=Mon, 14 Dec 2026 14:00:00 GMT; Max-Age=7200; path=/; samesite=lax'],
                ['set-cookie', 'laravel_session=eyJpdiI6ImN1WkZ5Y3hBTUN0dFZ6S2pPQ1JxUmc9PSIsInZhbHVlIjoi; expires=Mon, 14 Dec 2026 14:00:00 GMT; Max-Age=7200; path=/; httponly; samesite=lax'],
            ];
            break;
        case '/retain':
            // ?bytes=N: keeps N more bytes for the life of this worker, the
            // way a leaking application grows, for max_worker_memory tests.
            parse_str($request['query'], $query);
            $GLOBALS['hamster_retained'][] = str_repeat('r', (int) ($query['bytes'] ?? 0));
            $response['body'] = (string) memory_get_usage();
            break;
        case '/big':
        case '/big-then-exit':
        case '/early-big':
            // ?bytes=N: a response of N bytes, for bodies larger than a frame.
            parse_str($request['query'], $query);
            $bytes = (int) ($query['bytes'] ?? 0);
            $response['headers'] = [['content-type', 'application/octet-stream']];
            $response['body'] = substr(str_repeat('0123456789abcdef', intdiv($bytes, 16) + 1), 0, $bytes);
            break;
        case '/delay':
            $response['body'] = 'delayed';
            break;
        case '/shared-body':
            $response['body'] = hamster_shared_body_file() === null ? 'no' : 'yes';
            break;
        case '/bulk':
            $response['body'] = hamster_bulk_output() === null ? 'no' : 'yes';
            break;
        case '/ring':
            $ring = hamster_ring();
            $response['body'] = $ring === null ? 'no' : ($ring->map === null ? 'file' : 'mapped');
            break;
        case '/exit-after-response':
            $response['body'] = 'exiting';
            break;
        case '/early-mode':
            $response['body'] = getenv('HAMSTER_RESPOND_BEFORE_CLEANUP') === false ? 'unset' : 'set';
            break;
        case '/early':
        case '/early-then-exit':
        case '/early-wrong-id':
            $response['body'] = 'early';
            break;
    }

    // /big-then-exit sends only the first part of its response, then dies,
    // so the client has the head and part of the body when the worker fails.
    if ($request['path'] === '/big-then-exit') {
        $payload = hamster_encode_response($response);
        hamster_write_all($stdout, pack('N', HAMSTER_PART_BYTES + 1) . chr(HAMSTER_PART));
        hamster_write_all($stdout, substr($payload, 0, HAMSTER_PART_BYTES));
        exit(44);
    }

    // /early* answer first and then "clean up" for ms milliseconds, recording
    // the finished cleanup in requestCount so /state can prove ordering.
    $early = str_starts_with($request['path'], '/early') && $request['path'] !== '/early-mode';
    if ($early && hamster_respond_before_cleanup()) {
        hamster_write_frame($stdout, hamster_before_cleanup(hamster_encode_response_frame($response)));
        usleep(min(10_000, max(0, (int) ($query['ms'] ?? 0))) * 1000);
        if ($request['path'] === '/early-then-exit') {
            exit(43);
        }
        $application->requestCount += 1000;
        hamster_send_cleanup_done($stdout, $request['path'] === '/early-wrong-id' ? $request['id'] + 1 : $request['id']);
        continue;
    }
    if ($early) {
        // Without the option the same cleanup happens before the only response.
        usleep(min(10_000, max(0, (int) ($query['ms'] ?? 0))) * 1000);
    }

    hamster_write_frame($stdout, hamster_encode_response_frame($response));
    if ($request['path'] === '/exit-after-response') {
        exit(0);
    }
}
