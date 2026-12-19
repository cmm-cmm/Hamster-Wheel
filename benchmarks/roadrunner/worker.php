<?php

declare(strict_types=1);

// RoadRunner counterpart of the hello, json and echo routes of
// fixtures/php-worker/worker.php: same bodies, statuses and headers.
require __DIR__ . '/vendor/autoload.php';

use Spiral\RoadRunner\Http\HttpWorker;
use Spiral\RoadRunner\Worker;

$worker = new HttpWorker(Worker::create());
while (($request = $worker->waitRequest()) !== null) {
    $path = parse_url($request->uri, PHP_URL_PATH);
    switch ($path) {
        case '/json':
            $worker->respond(200, json_encode(['message' => 'Hello from PHP'], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES),
                ['Content-Type' => ['application/json']]);
            break;
        case '/echo':
            $worker->respond(201, $request->body, [
                'Content-Type' => ['application/octet-stream'],
                'X-Php-Worker' => ['persistent'],
                'X-Repeat' => ['one', 'two'],
            ]);
            break;
        default:
            $worker->respond(200, 'Hello from PHP', ['Content-Type' => ['text/plain; charset=utf-8']]);
    }
}
