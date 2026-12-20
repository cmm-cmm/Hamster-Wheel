<?php

declare(strict_types=1);

namespace Illuminate\Foundation {
    class Application {}
}

namespace Illuminate\Http {
    class Request {}
}

namespace Symfony\Component\HttpFoundation {
    class HeaderBag
    {
        public function allPreserveCase(): array
        {
            return ['Content-Type' => ['text/plain']];
        }
    }

    class Response
    {
        public HeaderBag $headers;

        public function __construct(private string $content, private int $status = 200)
        {
            $this->headers = new HeaderBag();
        }

        public function getContent(): string { return $this->content; }
        public function getStatusCode(): int { return $this->status; }
    }

    class StreamedResponse extends Response
    {
        /** @var callable|null */
        private $callback;

        public function __construct(?callable $callback = null, int $status = 200)
        {
            parent::__construct('', $status);
            $this->callback = $callback;
        }

        public function sendContent(): static
        {
            ($this->callback)();
            return $this;
        }
    }
    class BinaryFileResponse extends Response {}
}

namespace Laravel\Octane {
    class RequestContext
    {
        public function __construct(public array $data = []) {}
        public function __get(string $key): mixed { return $this->data[$key]; }
    }

    class OctaneResponse
    {
        public function __construct(public $response, public ?string $outputBuffer = null) {}
    }
}

namespace Laravel\Octane\Contracts {
    interface Client
    {
        public function marshalRequest(\Laravel\Octane\RequestContext $context): array;
        public function respond(\Laravel\Octane\RequestContext $context, \Laravel\Octane\OctaneResponse $response): void;
        public function error(\Throwable $error, \Illuminate\Foundation\Application $app, \Illuminate\Http\Request $request, \Laravel\Octane\RequestContext $context): void;
    }

    interface StoppableClient extends Client
    {
        public function stop(): void;
    }
}

namespace {
    require __DIR__ . '/protocol.php';
    require __DIR__ . '/adapter_support.php';

    function hamster_response_headers($response): array
    {
        return [['Content-Type', 'text/plain']];
    }

    function hamster_response_body($response): string
    {
        return $response->getContent();
    }

    require __DIR__ . '/laravel_octane_client.php';

    $checks = 0;
    $failures = 0;
    function check(string $name, mixed $actual, mixed $expected): void
    {
        global $checks, $failures;
        $checks++;
        if ($actual !== $expected) {
            $failures++;
            fwrite(STDERR, "FAIL {$name}: expected " . var_export($expected, true)
                . ', got ' . var_export($actual, true) . "\n");
        }
    }

    $stream = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($stream);
    $context = new \Laravel\Octane\RequestContext(['id' => 41, 'request' => new \Illuminate\Http\Request()]);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\Response('body'),
        'prefix-'
    ));
    check('respond stages without making bytes visible', ftell($stream), 0);
    $earlyFlushRejected = null;
    try {
        $client->flushResponse();
    } catch (RuntimeException $error) {
        $earlyFlushRejected = $error->getMessage();
    }
    check(
        'flush is rejected before cleanup completes',
        $earlyFlushRejected,
        'refusing to flush a response before cleanup completed'
    );
    check('rejected early flush emits no bytes', ftell($stream), 0);
    $client->markCleanupCompleted();
    $client->flushResponse();
    check('flush makes one frame visible', ftell($stream) > 4, true);

    rewind($stream);
    $length = unpack('Nlength', fread($stream, 4))['length'];
    $payload = fread($stream, $length);
    $offset = 1;
    check('staged response kind', ord($payload[0]), HAMSTER_RESPONSE);
    check('staged response id', hamster_u64($payload, $offset), 41);
    check('staged response status', hamster_u16($payload, $offset), 200);
    $headerCount = hamster_u16($payload, $offset);
    for ($i = 0; $i < $headerCount; $i++) {
        hamster_bytes_u16($payload, $offset);
        hamster_bytes_u32($payload, $offset);
    }
    check('ordinary output is prefixed exactly once', hamster_bytes_u32($payload, $offset), 'prefix-body');

    $retired = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($retired);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\Response('success')
    ));
    $client->stop();
    check('retiring client leaves staged response invisible', ftell($retired), 0);
    check('stopped client retires generation', $client->shouldStop(), true);

    $large = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($large);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\Response(str_repeat('x', HAMSTER_MAX_FRAME))
    ));
    $client->markCleanupCompleted();
    $client->flushResponse();
    rewind($large);
    $length = unpack('Nlength', fread($large, 4))['length'];
    $payload = fread($large, $length);
    $offset = 9;
    check('an oversized response is answered 500', hamster_u16($payload, $offset), 500);
    check('the replacement frame fits the protocol', $length <= HAMSTER_MAX_FRAME, true);

    // respond_before_cleanup: the response is visible at once as kind 6, and
    // the flush after cleanup is CLEANUP_DONE for the same request.
    $early = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($early, true);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\Response('early')
    ));
    $afterRespond = ftell($early);
    check('early response is visible before cleanup', $afterRespond > 4, true);
    $reportRejected = null;
    try {
        $client->flushResponse();
    } catch (RuntimeException $error) {
        $reportRejected = $error->getMessage();
    }
    check('cleanup is not reported before it completes', $reportRejected, 'refusing to report cleanup before it completed');
    $client->markCleanupCompleted();
    $client->flushResponse();
    rewind($early);
    $length = unpack('Nlength', fread($early, 4))['length'];
    $payload = fread($early, $length);
    check('early response kind', ord($payload[0]), HAMSTER_RESPONSE_BEFORE_CLEANUP);
    $offset = 1;
    check('early response id', hamster_u64($payload, $offset), 41);
    $length = unpack('Nlength', fread($early, 4))['length'];
    $done = fread($early, $length);
    check('cleanup done frame', [ord($done[0]), strlen($done)], [HAMSTER_CLEANUP_DONE, 9]);
    $offset = 1;
    check('cleanup done id', hamster_u64($done, $offset), 41);
    check('nothing else is written', fread($early, 1), '');

    $failedAfter = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($failedAfter, true);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\Response('early')
    ));
    $written = ftell($failedAfter);
    $client->error(
        new RuntimeException('listener failed'),
        new \Illuminate\Foundation\Application(),
        new \Illuminate\Http\Request(),
        $context
    );
    check('an error after an early response writes nothing more', ftell($failedAfter), $written);
    check('an error after an early response retires the worker', $client->shouldStop(), true);

    // A body larger than one frame is staged as head and body and written as
    // PART frames, including when it goes before cleanup.
    putenv('HAMSTER_MAX_RESPONSE_SIZE=' . (4 * HAMSTER_MAX_FRAME));
    $largeBody = str_repeat('L', HAMSTER_MAX_FRAME + 100);
    $joinParts = static function ($stream): array {
        rewind($stream);
        $kinds = [];
        $joined = '';
        while (($prefix = fread($stream, 4)) !== '') {
            $length = unpack('Nlength', $prefix)['length'];
            $frame = '';
            while (strlen($frame) < $length) {
                $frame .= fread($stream, $length - strlen($frame));
            }
            $kinds[] = ord($frame[0]);
            $joined .= substr($frame, 1);
        }
        return [$kinds, $joined];
    };
    foreach ([false, true] as $beforeCleanup) {
        $large = fopen('php://memory', 'w+b');
        $client = new HamsterOctaneClient($large, $beforeCleanup);
        $client->respond($context, new \Laravel\Octane\OctaneResponse(
            new \Symfony\Component\HttpFoundation\Response($largeBody)
        ));
        if (! $beforeCleanup) {
            $client->markCleanupCompleted();
            $client->flushResponse();
        }
        [$kinds, $joined] = $joinParts($large);
        $kind = $beforeCleanup ? HAMSTER_RESPONSE_BEFORE_CLEANUP : HAMSTER_RESPONSE;
        check(
            'a large response goes as parts' . ($beforeCleanup ? ' before cleanup' : ''),
            [$kinds, ord($joined[0]), substr($joined, -strlen($largeBody)) === $largeBody],
            [[HAMSTER_PART, HAMSTER_LAST_PART], $kind, true]
        );
    }
    putenv('HAMSTER_MAX_RESPONSE_SIZE');

    // A StreamedResponse goes out from respond() as it prints, and its end
    // waits for cleanup.
    $streamed = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($streamed, true);
    $piecesSeen = [];
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\StreamedResponse(static function () use ($streamed, &$piecesSeen): void {
            echo "data: one\n\n";
            flush();
            $piecesSeen[] = ftell($streamed);
            echo "data: two\n\n";
        }),
        'echoed-before'
    ));
    $frames = static function ($stream): array {
        rewind($stream);
        $out = [];
        while (($prefix = fread($stream, 4)) !== '') {
            $length = unpack('Nlength', $prefix)['length'];
            $frame = fread($stream, $length);
            $out[] = [ord($frame[0]), substr($frame, 9)];
        }
        return $out;
    };
    $sent = $frames($streamed);
    check('a streamed response starts with its head', $sent[0][0], HAMSTER_STREAM_HEAD);
    check('each print is a chunk as it happens', $piecesSeen[0] > 0, true);
    check(
        'the printed pieces follow as chunks',
        array_slice($sent, 1),
        [[HAMSTER_STREAM_CHUNK, "data: one\n\n"], [HAMSTER_STREAM_CHUNK, "data: two\n\n"]]
    );
    $endRejected = null;
    try {
        $client->flushResponse();
    } catch (RuntimeException $error) {
        $endRejected = $error->getMessage();
    }
    check('a stream does not end before cleanup', $endRejected, 'refusing to end a stream before cleanup completed');
    $client->markCleanupCompleted();
    $client->flushResponse();
    $sent = $frames($streamed);
    check('the stream ends after cleanup', [count($sent), $sent[3][0]], [4, HAMSTER_STREAM_END]);

    $streamFailed = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($streamFailed);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\StreamedResponse(static function (): void {
            echo 'partial';
        })
    ));
    $written = ftell($streamFailed);
    $client->error(
        new RuntimeException('listener failed'),
        new \Illuminate\Foundation\Application(),
        new \Illuminate\Http\Request(),
        $context
    );
    check('an error inside a stream writes no end', [ftell($streamFailed), $client->shouldStop()], [$written, true]);

    putenv('HAMSTER_STREAM_RESPONSES=0');
    $collected = fopen('php://memory', 'w+b');
    $client = new HamsterOctaneClient($collected);
    $client->respond($context, new \Laravel\Octane\OctaneResponse(
        new \Symfony\Component\HttpFoundation\StreamedResponse(static fn () => null)
    ));
    check('HAMSTER_STREAM_RESPONSES=0 stages the response whole', ftell($collected), 0);
    putenv('HAMSTER_STREAM_RESPONSES');

    if ($failures > 0) {
        fwrite(STDERR, "{$failures} of {$checks} checks failed\n");
        exit(1);
    }
    fwrite(STDOUT, "{$checks} checks passed\n");
}
