<?php

declare(strict_types=1);

use Illuminate\Foundation\Application;
use Illuminate\Http\Request;
use Laravel\Octane\Contracts\Client;
use Laravel\Octane\Contracts\StoppableClient;
use Laravel\Octane\OctaneResponse;
use Laravel\Octane\RequestContext;

/**
 * Hamster protocol adapter for Laravel Octane.
 *
 * Responses are encoded but not written from respond(). Octane still has to
 * run terminating middleware and lifecycle listeners after that call. Rust
 * must not make this generation reusable until those operations and Hamster's
 * resource boundary have succeeded, so the worker explicitly flushes the
 * staged frame afterwards.
 *
 * With HAMSTER_RESPOND_BEFORE_CLEANUP=1 (set by the server only for a pool
 * with php.respond_before_cleanup) respond() writes the frame at once as
 * RESPONSE_BEFORE_CLEANUP, and flushResponse() sends CLEANUP_DONE instead.
 * Rust keeps the generation busy until then, so the guarantee above still
 * holds for the next request; what changes is that the client no longer
 * waits for cleanup. An error after the early response stops the worker
 * without CLEANUP_DONE, which retires the generation.
 *
 * A StreamedResponse is sent as a stream from respond(): its head at once,
 * each piece its callback prints as it prints it, and STREAM_END from
 * flushResponse() once cleanup completed. An error after the stream started
 * stops the worker without STREAM_END, which cuts the client's response and
 * retires the generation. HAMSTER_STREAM_RESPONSES=0 collects it whole.
 */
final class HamsterOctaneClient implements Client, StoppableClient
{
    private string|HamsterLargeResponse|null $pendingFrame = null;
    private bool $stopped = false;
    private bool $cleanupCompleted = false;
    /** Request ID whose response already went out before cleanup. */
    private ?int $sentBeforeCleanup = null;
    /** Request ID whose streamed response still waits for STREAM_END. */
    private ?int $streaming = null;
    /** @var resource|null The worker's request stream, read for CANCEL. */
    private $stdin = null;

    /** @param resource $stdout */
    public function __construct(private $stdout, private bool $respondBeforeCleanup = false) {}

    /**
     * Writes to $stdout from now on: a worker forked under php.prefork has
     * its own connection, not the stream the client was built with.
     *
     * @param resource $stdout
     */
    public function useStream($stdout): void
    {
        $this->stdout = $stdout;
    }

    /**
     * The worker's request stream, so a streamed response can stop once the
     * server reports that its client has gone.
     *
     * @param resource $stdin
     */
    public function useInput($stdin): void
    {
        $this->stdin = $stdin;
    }

    public function marshalRequest(RequestContext $context): array
    {
        return [$context->request, $context];
    }

    public function respond(RequestContext $context, OctaneResponse $octaneResponse): void
    {
        $response = $octaneResponse->response;
        if ($response instanceof Symfony\Component\HttpFoundation\StreamedResponse
            && ! hamster_streaming_disabled()) {
            $this->stream($context->id, $response);
            return;
        }
        $body = hamster_response_body($response);
        if ($octaneResponse->outputBuffer !== null
            && $octaneResponse->outputBuffer !== ''
            && ! $response instanceof Symfony\Component\HttpFoundation\StreamedResponse
            && ! $response instanceof Symfony\Component\HttpFoundation\BinaryFileResponse) {
            $body = $octaneResponse->outputBuffer . $body;
        }

        $this->stage($context->id, $response->getStatusCode(), hamster_response_headers($response), $body);
        if ($this->respondBeforeCleanup) {
            $frame = $this->pendingFrame;
            $this->pendingFrame = null;
            $this->sentBeforeCleanup = $context->id;
            hamster_before_cleanup_in_place($frame);
            hamster_write_frame($this->stdout, $frame);
        }
    }

    public function error(
        \Throwable $error,
        Application $app,
        Request $request,
        RequestContext $context
    ): void {
        $this->stopped = true;
        if ($this->sentBeforeCleanup !== null || $this->streaming !== null) {
            // The client already has its response; stopping without
            // CLEANUP_DONE is what retires this generation.
            return;
        }
        $this->stage($context->id, 500, [['Content-Type', 'text/plain; charset=UTF-8']], 'Internal Server Error');
    }

    public function stop(): void
    {
        $this->stopped = true;
    }

    public function shouldStop(): bool
    {
        return $this->stopped;
    }

    /** Open the protocol commit gate after every request cleanup succeeded. */
    public function markCleanupCompleted(): void
    {
        if ($this->pendingFrame === null && $this->sentBeforeCleanup === null && $this->streaming === null) {
            throw new RuntimeException('cannot complete cleanup without a staged response');
        }
        $this->cleanupCompleted = true;
    }

    public function flushResponse(): void
    {
        if ($this->streaming !== null) {
            if (! $this->cleanupCompleted) {
                throw new RuntimeException('refusing to end a stream before cleanup completed');
            }
            $id = $this->streaming;
            $this->streaming = null;
            $this->cleanupCompleted = false;
            hamster_stream_end($this->stdout, $id);
            return;
        }
        if ($this->sentBeforeCleanup !== null) {
            if (! $this->cleanupCompleted) {
                throw new RuntimeException('refusing to report cleanup before it completed');
            }
            $id = $this->sentBeforeCleanup;
            $this->sentBeforeCleanup = null;
            $this->cleanupCompleted = false;
            hamster_send_cleanup_done($this->stdout, $id);
            return;
        }
        if ($this->pendingFrame === null) {
            throw new RuntimeException('Octane completed without producing a response');
        }
        if (! $this->cleanupCompleted) {
            throw new RuntimeException('refusing to flush a response before cleanup completed');
        }
        $frame = $this->pendingFrame;
        $this->pendingFrame = null;
        $this->cleanupCompleted = false;
        hamster_write_frame($this->stdout, $frame);
    }

    private function stream(int $id, Symfony\Component\HttpFoundation\StreamedResponse $response): void
    {
        if ($this->pendingFrame !== null || $this->sentBeforeCleanup !== null || $this->streaming !== null) {
            throw new RuntimeException('Octane attempted to produce more than one response');
        }
        $this->cleanupCompleted = false;
        hamster_stream_start($this->stdout, $id, $response->getStatusCode(), hamster_response_headers($response));
        $this->streaming = $id;
        hamster_stream_output($this->stdin, $this->stdout, $id, static function () use ($response): void {
            $response->sendContent();
        });
    }

    /** @param list<array{0:string,1:string}> $headers */
    private function stage(int $id, int $status, array $headers, string $body): void
    {
        if ($this->pendingFrame !== null || $this->sentBeforeCleanup !== null || $this->streaming !== null) {
            throw new RuntimeException('Octane attempted to produce more than one response');
        }
        $this->cleanupCompleted = false;
        // A response the protocol cannot carry becomes a 500 here rather than
        // a failed write later, which would kill this healthy generation.
        $this->pendingFrame = hamster_response_frame($id, $status, $headers, $body, 'laravel worker');
    }
}
